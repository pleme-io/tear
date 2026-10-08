#![cfg(feature = "bench-probes")]

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Duration, Instant};

use makimono::{Guarantee, JournalSync};
use tear_types::probes::DUMP_ENV;

#[allow(dead_code)]
mod common;

use common::*;

const KEYS: u32 = 5;

fn dump(dir: &Path, pid: u32) -> BTreeMap<String, u64> {
    let path = dir.join(format!("holder-{pid}.tsv"));
    let until = Instant::now() + Duration::from_secs(10);
    let body = loop {
        if let Ok(body) = std::fs::read_to_string(&path) {
            break body;
        }
        assert!(Instant::now() < until, "holder {pid} wrote no probe dump");
        std::thread::sleep(Duration::from_millis(20));
    };
    body.lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split('\t');
            match (cols.next(), cols.next(), cols.next()) {
                (Some("counter"), Some(name), Some(v)) => Some((name.to_string(), v.parse().ok()?)),
                _ => None,
            }
        })
        .collect()
}

fn typed_then_exited(tag: &str, sync: JournalSync) -> BTreeMap<String, u64> {
    let t = Scratch::new(tag);
    let mut rv = revival(&t.0);
    rv.program.program = env!("CARGO_BIN_EXE_tamotsu").into();
    rv.args.bounds.sync = sync;
    let probes = t.0.join("probes");
    std::fs::create_dir_all(&probes).unwrap();
    rv.env
        .push((DUMP_ENV.into(), probes.to_string_lossy().into_owned()));
    let mut holder = spawn_holder(&rv);
    let mut raw = Raw::attached(&rv.args.socket, 0, None);
    for i in 0..KEYS {
        raw.write(format!("echo key-$(({i}+100))\n").as_bytes());
        assert!(
            raw.until_text(&format!("key-{}", i + 100), Duration::from_secs(10)),
            "{}",
            holder_log(&rv)
        );
    }
    raw.write(b"exit\n");
    let _ = raw.until_quiet_or_eof(Duration::from_secs(2), Duration::from_secs(10));
    let pid = holder.id();
    let _ = holder.wait();
    dump(&probes, pid)
}

fn read(c: &BTreeMap<String, u64>, name: &str) -> u64 {
    c.get(name).copied().unwrap_or(0)
}

#[test]
fn group_commit_flushes_nothing_on_the_pump_and_the_exit_lands_the_tail() {
    let c = typed_then_exited(
        "beside",
        JournalSync::GroupCommit {
            guarantee: Guarantee::HandedToDevice,
            interval_ms: NonZeroU64::new(3_600_000).unwrap(),
            max_unsynced_bytes: NonZeroU64::new(1 << 30).unwrap(),
        },
    );
    assert_eq!(read(&c, "journal-syncs-in-append"), 0, "{c:?}");
    assert_eq!(read(&c, "journal-unlinks-in-append"), 0, "{c:?}");
    assert!(
        read(&c, "journal-syncs") >= 2,
        "the first segment's directory and, at exit, the tail no interval reached: {c:?}"
    );
}

#[test]
fn write_ahead_flushes_on_the_pump_before_every_forward() {
    let c = typed_then_exited(
        "ahead",
        JournalSync::WriteAhead {
            guarantee: Guarantee::HandedToDevice,
        },
    );
    assert!(
        read(&c, "journal-syncs-in-append") > u64::from(KEYS),
        "a flush per read of the shell's output: {c:?}"
    );
}

#[test]
fn page_cache_never_flushes_the_journal() {
    let c = typed_then_exited("pagecache", JournalSync::PageCache);
    assert_eq!(read(&c, "journal-syncs"), 0, "{c:?}");
    assert_eq!(read(&c, "journal-syncs-in-append"), 0, "{c:?}");
}
