use std::collections::BTreeSet;

use tear_bench::matrix::{
    Budget, Case, Cell, Control, ControlKind, Floor, Handover, Input, JournalSync, LANDED, Metric,
    Remote, Rung, Stat, Variant, WINDOW_CELLS, cells, durability_of, durability_row, host_role_row,
    red_set, row, transport_row,
};
use tear_bench::verdict::{FloorSet, Preconditions, Verdict, derive};
use tear_client::Transport;
use tear_config::SessionDurability;
use tear_types::{Durability, HostRole};

const PENDING_CELLS: usize = 50;
const BUDGETED_CELLS: &[(Case, Metric)] = &[
    (Case::C2, Metric::WireBytes),
    (Case::C2, Metric::Encodes),
    (Case::C3, Metric::Rpcs),
    (Case::C3, Metric::Present),
    (Case::C3, Metric::Loss),
    (Case::C4, Metric::EchoPause),
    (Case::C4, Metric::EchoPauseHop),
    (Case::C4, Metric::Spikes),
    (Case::C4, Metric::Periodic),
    (Case::C4, Metric::Flushes),
    (Case::C4, Metric::Loss),
    (Case::C6(Remote::Tcp), Metric::Loss),
    (Case::C7(Handover::Attach), Metric::Replays),
    (Case::C7(Handover::Attach), Metric::Modes),
    (Case::C7(Handover::Readopt), Metric::Authorities),
    (Case::C9, Metric::Loss),
    (Case::C12(Input::Keys), Metric::Key),
    (Case::C12(Input::Keys), Metric::Rpcs),
    (Case::C12(Input::Keys), Metric::WireBytes),
    (Case::C12(Input::Paste), Metric::Loss),
    (Case::C13, Metric::Flushes),
];

#[test]
fn the_matrix_declares_all_thirteen_cases_with_their_sub_variants() {
    let numbers: BTreeSet<u8> = Case::ALL.iter().map(|c| c.number()).collect();
    assert_eq!(numbers.len(), 13);
    assert_eq!(
        Case::ALL.len(),
        13 - 3 + Remote::ALL.len() + Handover::ALL.len() + Input::ALL.len()
    );
    let names: BTreeSet<String> = Case::ALL.iter().map(|c| c.name()).collect();
    assert_eq!(names.len(), Case::ALL.len());
    for (i, c) in Case::ALL.iter().enumerate() {
        assert_eq!(c.index(), i);
        assert_eq!(Case::parse(&c.name()), Some(*c));
    }
    assert_eq!(cells().len(), Case::ALL.len() * Metric::ALL.len());
}

#[test]
fn every_cell_is_pending_or_not_applicable_until_its_rung_lands() {
    assert_eq!(
        LANDED,
        &[
            Rung::R1,
            Rung::R3,
            Rung::R4,
            Rung::R5,
            Rung::R6,
            Rung::R7,
            Rung::R10,
            Rung::R17
        ]
    );
    let mut pending = 0;
    let mut budgeted = Vec::new();
    for cell in cells() {
        match cell.budget() {
            Budget::Pending {
                rung,
                today,
                receipt,
            } => {
                pending += 1;
                assert!(!LANDED.contains(&rung), "{}", cell.name());
                assert!(!today.is_empty() && !receipt.is_empty(), "{}", cell.name());
            }
            Budget::NotApplicable { why } => assert!(!why.is_empty(), "{}", cell.name()),
            _ => budgeted.push((cell.case, cell.metric)),
        }
    }
    assert_eq!(pending, PENDING_CELLS, "a §2 cell was added or lost");
    assert_eq!(
        budgeted, BUDGETED_CELLS,
        "only landed rungs' cells carry budgets"
    );
    for (case, metric) in BUDGETED_CELLS {
        let want = match (case, metric) {
            (Case::C2, Metric::WireBytes) => Budget::Bytes { max: 1_044 },
            (Case::C2, Metric::Encodes) => Budget::Floor {
                floor: Floor::SerializeRaw,
                stat: Stat::P50,
                k: 3.0,
            },
            (Case::C3, Metric::Present) => Budget::Floor {
                floor: Floor::WakeRunLoop,
                stat: Stat::P50,
                k: 310.0,
            },
            (Case::C4, Metric::Loss) => Budget::Bytes { max: 0 },
            (Case::C4, Metric::EchoPause) => Budget::Floor {
                floor: Floor::PageCachePause,
                stat: Stat::P50,
                k: 1.5,
            },
            (Case::C4, Metric::EchoPauseHop) => Budget::Floor {
                floor: Floor::PageCacheHop,
                stat: Stat::P50,
                k: 2.0,
            },
            (Case::C4, Metric::Periodic) | (Case::C12(Input::Keys), Metric::Rpcs) => {
                Budget::Count { max: 1 }
            }
            (Case::C4, Metric::Spikes) => Budget::Relative {
                floor: Floor::PageCacheSeries,
                k: 2.0,
                at_least: 4,
            },
            (Case::C7(Handover::Readopt), Metric::Authorities)
            | (Case::C7(Handover::Attach), Metric::Replays) => Budget::Exactly { n: 1 },
            (Case::C12(Input::Keys), Metric::Key) => Budget::Floor {
                floor: Floor::PlainKeyEcho,
                stat: Stat::P50,
                k: 1.25,
            },
            (Case::C12(Input::Keys), Metric::WireBytes) => Budget::Bytes {
                max: tear_bench::matrix::SEND_KEYS_FRAMES,
            },
            _ => Budget::Count { max: 0 },
        };
        assert_eq!(Cell::new(*case, *metric).budget(), want);
    }
}

#[test]
fn every_control_reddens_a_declared_cell_and_every_budgeted_cell_has_a_control() {
    for c in Control::ALL {
        let red = red_set(*c);
        assert!(!red.is_empty(), "{} reddens nothing", c.name());
        for cell in red {
            assert!(
                !matches!(cell.budget(), Budget::NotApplicable { .. }),
                "{} reddens the not-applicable {}",
                c.name(),
                cell.name()
            );
        }
    }
    let covered: Vec<Cell> = Control::ALL.iter().flat_map(|c| red_set(*c)).collect();
    for cell in cells().into_iter().filter(|c| c.budget().is_budgeted()) {
        assert!(
            covered.contains(&cell),
            "{} has no negative control",
            cell.name()
        );
    }
}

#[test]
fn faults_are_compiled_only_controls_and_name_their_rung() {
    for c in Control::ALL {
        if c.kind() == ControlKind::Fault {
            assert!(!c.today().is_empty());
        }
        assert!(c.rung().index() > 0, "{} names R0", c.name());
        assert_eq!(
            LANDED.contains(&c.rung()),
            red_set(*c).iter().any(|cell| cell.budget().is_budgeted()),
            "{} names {}: a control reddens a budgeted cell exactly when its rung has landed",
            c.name(),
            c.rung().name()
        );
    }
}

#[test]
fn product_variants_map_onto_rows() {
    for d in [Durability::ProcessBound, Durability::Held] {
        let r = durability_row(d);
        assert_eq!(durability_of(r.config), d);
        assert!(!r.cases.is_empty());
    }
    for s in [SessionDurability::ProcessBound, SessionDurability::Held] {
        assert_eq!(durability_row(durability_of(s)).config, s);
    }
    for h in [HostRole::Relay, HostRole::Host] {
        assert!(host_role_row(h).cells.contains(&Metric::Answers));
    }
    let unix = Transport::Unix("run/x.sock".into());
    let tcp = Transport::Tcp("127.0.0.1:1".parse().unwrap());
    assert!(transport_row(&tcp).cases.contains(&Case::C6(Remote::Tcp)));
    assert!(transport_row(&unix).cases.contains(&Case::C2));
}

#[test]
fn presets_have_unique_labels_and_render_today_s_config() {
    let labels: BTreeSet<String> = Variant::PRESETS.iter().map(|(_, v)| v.label()).collect();
    assert_eq!(labels.len(), Variant::PRESETS.len());
    for (name, v) in Variant::PRESETS {
        assert_eq!(&v.label(), name);
        assert_eq!(Variant::preset(name), Some(*v));
    }
    let parsed = |name: &str| {
        let yaml = Variant::preset(name).unwrap().config_yaml();
        let cfg: tear_config::TearConfig = serde_yaml_ng::from_str(&yaml).unwrap();
        (yaml, cfg.sessions.journal.sync)
    };
    let (held, sync) = parsed("held");
    assert!(held.contains("durability: held") && held.contains("fsync_interval_ms: 1000"));
    assert_eq!(sync, JournalSync::default());
    let (page, sync) = parsed("held-page-cache");
    assert!(
        page.contains("fsync_interval_ms: 86400000"),
        "a daemon before R17 reads this"
    );
    assert_eq!(sync, JournalSync::PageCache);
    let (wa, sync) = parsed("held-write-ahead");
    assert!(wa.contains("fsync_interval_ms: 0"));
    assert_eq!(sync, tear_bench::matrix::WRITE_AHEAD);
    assert!(!Variant::BOUND.config_yaml().contains("journal"));
}

#[test]
fn with_no_samples_no_cell_reads_within() {
    let floors = FloorSet::default();
    for cell in cells() {
        let v = derive(cell.budget(), &[], &floors, &Preconditions::met(1));
        if cell.budget().is_budgeted() {
            assert!(
                matches!(v, Verdict::Errored { .. }),
                "{}: {v:?}",
                cell.name()
            );
        } else {
            assert!(
                matches!(v, Verdict::Pending { .. } | Verdict::NotApplicable { .. }),
                "{}: {v:?}",
                cell.name()
            );
        }
    }
}

#[test]
fn an_audit_write_on_the_key_path_reddens_c13_flushes_and_nothing_else() {
    let cell = Cell::new(Case::C13, Metric::Flushes);
    let floors = FloorSet::default();
    let clean = derive(cell.budget(), &[0.0, 0.0], &floors, &Preconditions::met(1));
    assert!(matches!(clean, Verdict::Within { .. }));
    let faulted = derive(
        cell.budget(),
        &[200.0, 0.0],
        &floors,
        &Preconditions::met(1),
    );
    assert!(faulted.is_red());
    assert_eq!(red_set(Control::AuditEveryKey), vec![cell]);
    assert!(tear_bench::verdict::audit_control(Control::AuditEveryKey, &[(cell, faulted)]).is_ok());
    assert!(tear_bench::verdict::audit_control(Control::AuditEveryKey, &[(cell, clean)]).is_err());
}

#[test]
fn a_probe_backed_cell_reads_blind_in_a_build_without_probes_never_errored() {
    use tear_bench::harness::cases::{PROBE_BACKED, probes_reach};
    assert!(PROBE_BACKED.contains(&Cell::new(Case::C9, Metric::Loss)));
    for cell in PROBE_BACKED {
        let pre = Preconditions {
            probes: probes_reach(*cell),
            ..Preconditions::met(1)
        };
        let v = derive(Budget::Count { max: 0 }, &[], &FloorSet::default(), &pre);
        if cfg!(feature = "bench-probes") {
            assert!(matches!(v, Verdict::Errored { .. }), "{v:?}");
        } else {
            assert!(matches!(v, Verdict::Blind { .. }), "{v:?}");
        }
    }
}

#[cfg(feature = "bench-probes")]
#[test]
fn the_old_splitter_reddens_c9_loss_and_nothing_else_and_the_feeder_loses_nothing() {
    use tear_bench::harness::cases::{Split, split_losses};
    let cell = Cell::new(Case::C9, Metric::Loss);
    assert_eq!(cell.budget(), Budget::Count { max: 0 });
    let floors = FloorSet::default();
    let (kept, _) = split_losses(Split::Feeder).unwrap();
    let clean = derive(
        cell.budget(),
        &[f64::from(
            u32::try_from(kept).expect("a handful of corpora"),
        )],
        &floors,
        &Preconditions::met(1),
    );
    assert!(matches!(clean, Verdict::Within { .. }), "{clean:?}");
    let (lost, detail) = split_losses(Split::OldSplitter).unwrap();
    assert_eq!(lost, 3, "{detail}");
    let faulted = derive(
        cell.budget(),
        &[f64::from(
            u32::try_from(lost).expect("a handful of corpora"),
        )],
        &floors,
        &Preconditions::met(1),
    );
    assert!(faulted.is_red());
    assert_eq!(red_set(Control::OldSplitter), vec![cell]);
    assert!(tear_bench::verdict::audit_control(Control::OldSplitter, &[(cell, faulted)]).is_ok());
    assert!(tear_bench::verdict::audit_control(Control::OldSplitter, &[(cell, clean)]).is_err());
}

#[test]
fn the_pre_r3_wire_reddens_exactly_the_r3_loss_cells() {
    let floors = FloorSet::default();
    let pre = Preconditions::met(1);
    let over = |cell: Cell, values: &[f64]| derive(cell.budget(), values, &floors, &pre);
    let keys = Cell::new(Case::C3, Metric::Loss);
    let tokened = Cell::new(Case::C6(Remote::Tcp), Metric::Loss);
    let paste = Cell::new(Case::C12(Input::Paste), Metric::Loss);
    assert!(matches!(over(keys, &[0.0, 0.0]), Verdict::Within { .. }));
    assert!(matches!(over(tokened, &[0.0]), Verdict::Within { .. }));
    assert!(matches!(over(paste, &[0.0, 0.0]), Verdict::Within { .. }));
    for (control, cell, red) in [
        (Control::ResponseSizeUnchecked, keys, &[0.0, 20.0][..]),
        (Control::LegacyReplay, keys, &[20.0, 40.0][..]),
        (Control::RawSubscribe, tokened, &[20.0][..]),
        (Control::UnchunkedInput, paste, &[16_777_228.0, 1.0][..]),
    ] {
        assert_eq!(red_set(control), vec![cell], "{}", control.name());
        assert_eq!(control.rung(), Rung::R3);
        let v = over(cell, red);
        assert!(v.is_red(), "{}: {v:?}", control.name());
        assert!(tear_bench::verdict::audit_control(control, &[(cell, v)]).is_ok());
        assert!(
            tear_bench::verdict::audit_control(control, &[(cell, over(cell, &[0.0]))]).is_err()
        );
    }
}

#[test]
fn an_idle_resident_window_s_get_pane_reddens_c3_rpcs_under_pane_fate_poll_and_nothing_else() {
    let cell = Cell::new(Case::C3, Metric::Rpcs);
    assert!(WINDOW_CELLS.contains(&cell));
    assert_eq!(cell.budget(), Budget::Count { max: 0 });
    assert_eq!(red_set(Control::PaneFatePoll), vec![cell]);
    let floors = FloorSet::default();
    let clean = derive(cell.budget(), &[0.0], &floors, &Preconditions::met(1));
    assert!(matches!(clean, Verdict::Within { .. }));
    let polled = derive(cell.budget(), &[600.0], &floors, &Preconditions::met(1));
    assert!(polled.is_red());
    assert!(tear_bench::verdict::audit_control(Control::PaneFatePoll, &[(cell, polled)]).is_ok());
    assert!(tear_bench::verdict::audit_control(Control::PaneFatePoll, &[(cell, clean)]).is_err());
    let no_mado = Preconditions {
        peer: Err("no --mado-bin".into()),
        ..Preconditions::met(1)
    };
    assert!(matches!(
        derive(cell.budget(), &[], &floors, &no_mado),
        Verdict::Blind { .. }
    ));
}

#[test]
fn a_window_whose_output_rings_nothing_reddens_c3_present_beyond_the_noise_band() {
    let cell = Cell::new(Case::C3, Metric::Present);
    assert!(WINDOW_CELLS.contains(&cell));
    assert_eq!(
        cell.budget(),
        Budget::Floor {
            floor: Floor::WakeRunLoop,
            stat: Stat::P50,
            k: 310.0
        }
    );
    assert_eq!(red_set(Control::WakeOff), vec![cell]);
    assert_eq!(Control::WakeOff.kind(), ControlKind::Fault);
    let mut floors = FloorSet::default();
    floors.add(Floor::WakeRunLoop, [6_460.0; 20]);
    let pre = Preconditions::met(20);
    let at = |ns: f64| derive(cell.budget(), &[ns; 24], &floors, &pre);
    let woken = at(540_000.0);
    assert!(matches!(woken, Verdict::Within { .. }), "{woken:?}");
    let ticked = at(7_680_000.0);
    assert!(ticked.is_red());
    assert!(tear_bench::verdict::audit_control(Control::WakeOff, &[(cell, ticked)]).is_ok());
    assert!(
        tear_bench::verdict::audit_control(Control::WakeOff, &[(cell, at(2_500_000.0))]).is_err(),
        "over the limit but inside the noise band is not a red run"
    );
    assert!(matches!(
        derive(cell.budget(), &[540_000.0; 12], &floors, &pre),
        Verdict::Blind { .. }
    ));
}

#[test]
fn the_rows_cite_the_receipts_section_two_names() {
    for case in Case::ALL {
        let r = row(case);
        assert!(r.receipt.starts_with('§'), "{}: {}", case.name(), r.receipt);
    }
}

#[test]
fn unsafe_code_lives_behind_exactly_one_allow() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut allows = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                let n = text.matches("allow(unsafe_code)").count();
                if n > 0 {
                    allows.push((p.strip_prefix(&src).unwrap().to_path_buf(), n));
                }
            }
        }
    }
    assert_eq!(allows, vec![(std::path::PathBuf::from("seam.rs"), 1)]);
    let lib = std::fs::read_to_string(src.join("lib.rs")).unwrap();
    assert!(lib.contains("#![deny(unsafe_code)]"));
}

#[cfg(feature = "bench-probes")]
#[test]
fn every_product_fault_has_a_control() {
    for f in tear_types::probes::Fault::ALL {
        let c = tear_bench::matrix::control_of_fault(*f);
        assert_eq!(c.kind(), ControlKind::Fault);
        assert_eq!(c.name(), f.name());
    }
}

#[test]
fn r4_s_controls_redden_exactly_its_two_cells() {
    let loss = Cell::new(Case::C4, Metric::Loss);
    let authorities = Cell::new(Case::C7(Handover::Readopt), Metric::Authorities);
    assert_eq!(red_set(Control::MuteSink), vec![loss]);
    assert_eq!(red_set(Control::StoreLeaseOff), vec![authorities]);
    let floors = FloorSet::default();
    let muted = derive(
        loss.budget(),
        &[2_621_440.0],
        &floors,
        &Preconditions::met(1),
    );
    assert!(tear_bench::verdict::audit_control(Control::MuteSink, &[(loss, muted)]).is_ok());
    let whole = derive(loss.budget(), &[0.0], &floors, &Preconditions::met(1));
    assert!(matches!(whole, Verdict::Within { .. }));
    let two = derive(
        authorities.budget(),
        &[2.0],
        &floors,
        &Preconditions::met(1),
    );
    assert!(
        tear_bench::verdict::audit_control(Control::StoreLeaseOff, &[(authorities, two)]).is_ok()
    );
    let one = derive(
        authorities.budget(),
        &[1.0],
        &floors,
        &Preconditions::met(1),
    );
    assert!(matches!(one, Verdict::Within { .. }));
    let orphaned = derive(
        authorities.budget(),
        &[0.0],
        &floors,
        &Preconditions::met(1),
    );
    assert!(
        orphaned.is_red(),
        "a pane no daemon takes input through is red, not within: {orphaned:?}"
    );
}

#[test]
fn integer_arrays_redden_exactly_c2_wire_bytes_and_encodes() {
    let pre = Preconditions::met(1);
    let mut floors = FloorSet::default();
    floors.add(Floor::SerializeRaw, [1_666.7; 20]);
    let bytes = Cell::new(Case::C2, Metric::WireBytes);
    let codec = Cell::new(Case::C2, Metric::Encodes);
    assert_eq!(red_set(Control::ArrayEncoder), vec![bytes, codec]);
    assert_eq!(Control::ArrayEncoder.rung(), Rung::R6);
    assert_eq!(Control::ArrayEncoder.kind(), ControlKind::Fault);
    let read = |cell: Cell, v: &[f64]| derive(cell.budget(), v, &floors, &pre);
    let byte_strings = [
        (bytes, read(bytes, &[1_042.0])),
        (codec, read(codec, &[4_175.0; 20])),
    ];
    assert!(
        byte_strings
            .iter()
            .all(|(_, v)| matches!(v, Verdict::Within { .. }))
    );
    let arrays = [
        (bytes, read(bytes, &[2_042.0])),
        (codec, read(codec, &[724_729.2; 20])),
    ];
    assert!(arrays.iter().all(|(_, v)| v.is_red()), "{arrays:?}");
    assert!(tear_bench::verdict::audit_control(Control::ArrayEncoder, &arrays).is_ok());
    assert!(tear_bench::verdict::audit_control(Control::ArrayEncoder, &byte_strings).is_err());
    let slower_but_inside_the_noise = [arrays[0].clone(), (codec, read(codec, &[6_500.0; 20]))];
    assert!(slower_but_inside_the_noise[1].1.is_red());
    assert!(
        tear_bench::verdict::audit_control(Control::ArrayEncoder, &slower_but_inside_the_noise)
            .is_err(),
        "a timing control must clear the noise band, not merely read over"
    );
    let no_floor = derive(codec.budget(), &[4_175.0; 20], &FloorSet::default(), &pre);
    assert!(matches!(no_floor, Verdict::Blind { .. }));
}

#[test]
fn a_loud_host_still_grades_a_control_s_count_cells() {
    use tear_bench::gate::{ControlRun, grade_control};
    let mut floors = FloorSet::default();
    floors.add(Floor::SerializeRaw, [1_666.7; 20]);
    let bytes = Cell::new(Case::C2, Metric::WireBytes);
    let codec = Cell::new(Case::C2, Metric::Encodes);
    let run = |wire: f64, ns: f64, quiet: Result<(), String>| {
        let mut values = vec![(bytes, wire)];
        values.extend([(codec, ns); 20]);
        grade_control(Control::ArrayEncoder, &values, &floors, &quiet)
    };
    let loud = || Err("uds-one-way 0.55x the reference".to_string());
    let (broken, why) = run(1_042.0, 724_729.2, loud());
    assert_eq!(broken, ControlRun::Failed, "{why}");
    assert!(why.contains("C2/wire-bytes"), "{why}");
    let (working, detail) = run(2_042.0, 724_729.2, loud());
    assert_eq!(working, ControlRun::Blind, "{detail}");
    assert!(
        detail.contains("C2/wire-bytes read over") && detail.contains("C2/encodes read blind"),
        "{detail}"
    );
    assert_eq!(run(2_042.0, 724_729.2, Ok(())).0, ControlRun::Reddened);
    assert_eq!(run(1_042.0, 724_729.2, Ok(())).0, ControlRun::Failed);
    assert_eq!(run(2_042.0, 4_175.0, Ok(())).0, ControlRun::Failed);
}

#[test]
fn r17_s_controls_redden_its_cells_and_a_clean_journal_reads_within() {
    use tear_bench::verdict::audit_control;
    let c4 = |m: Metric| Cell::new(Case::C4, m);
    assert_eq!(
        red_set(Control::JournalWriteAhead),
        vec![
            c4(Metric::Spikes),
            c4(Metric::EchoPause),
            c4(Metric::EchoPauseHop),
            c4(Metric::Flushes)
        ]
    );
    assert_eq!(
        red_set(Control::InlineFlush),
        vec![c4(Metric::Periodic), c4(Metric::Flushes)]
    );
    assert_eq!(Control::InlineFlush.kind(), ControlKind::Fault);
    assert_eq!(
        Control::JournalWriteAhead.kind(),
        ControlKind::KeptConfiguration
    );
    let mut floors = FloorSet::default();
    floors.add(Floor::PageCacheSeries, [3.0]);
    floors.add(Floor::PageCachePause, [300_000.0; 20]);
    floors.add(Floor::PageCacheHop, [240_000.0; 20]);
    let pre = Preconditions::met(1);
    let at = |m: Metric, v: &[f64]| (c4(m), derive(c4(m).budget(), v, &floors, &pre));
    let clean = [
        at(Metric::Spikes, &[5.0]),
        at(Metric::Periodic, &[1.0]),
        at(Metric::EchoPause, &[310_000.0; 20]),
        at(Metric::EchoPauseHop, &[250_000.0; 20]),
        at(Metric::Flushes, &[0.0]),
    ];
    for (cell, v) in &clean {
        assert!(
            matches!(v, Verdict::Within { .. }),
            "{}: {v:?}",
            cell.name()
        );
    }
    let ahead = [
        at(Metric::Spikes, &[1_500.0]),
        at(Metric::EchoPause, &[5_200_000.0; 20]),
        at(Metric::EchoPauseHop, &[4_900_000.0; 20]),
        at(Metric::Flushes, &[301.0]),
    ];
    assert!(audit_control(Control::JournalWriteAhead, &ahead).is_ok());
    assert!(audit_control(Control::JournalWriteAhead, &clean).is_err());
    let inline = [at(Metric::Periodic, &[7.0]), at(Metric::Flushes, &[19.0])];
    assert!(audit_control(Control::InlineFlush, &inline).is_ok());
    assert!(audit_control(Control::InlineFlush, &clean).is_err());
}

#[test]
fn every_journal_policy_maps_onto_a_row_and_a_label() {
    use tear_bench::matrix::{Guarantee, journal_label, journal_variant_label};
    let nz = |n: u64| std::num::NonZeroU64::new(n).unwrap();
    let mut labels = BTreeSet::new();
    let mut policies = vec![JournalSync::PageCache];
    for g in Guarantee::ALL {
        policies.push(JournalSync::WriteAhead { guarantee: g });
        policies.push(JournalSync::GroupCommit {
            guarantee: g,
            interval_ms: nz(1_000),
            max_unsynced_bytes: nz(1 << 20),
        });
    }
    for p in &policies {
        assert!(!journal_label(*p).is_empty());
        assert!(labels.insert(journal_variant_label(*p)), "{p:?}");
    }
}
