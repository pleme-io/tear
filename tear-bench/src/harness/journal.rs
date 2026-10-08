use std::fs::{self, File};
use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use makimono::JournalBounds;
use tamotsu::HoldArgs;
use tamotsu::proto::{FromHolder, PROTO, ToHolder, read_from_holder, write_to_holder};
use tear_types::PaneId;

use super::daemon::Daemon;
use super::rig::{Rig, drain, wait_byte};
use super::{COLS, ECHO_SCRIPT, FLOOD_SCRIPT, Harness, ROWS, Tag, files, isolation, procs};
use crate::matrix::{
    Case, Cell, Floor, JournalSync, Metric, PAGE_CACHE_LEGACY_MS, Variant, journal_variant_label,
};
use crate::receipt::{Sample, Unit};

pub const PAUSE: Duration = Duration::from_millis(1_500);
pub const PAUSE_KEYS: usize = 20;
pub const FLUSH_KEYS: usize = 300;
const KEY_PERIOD: Duration = Duration::from_millis(10);
const DUMP_WAIT: Duration = Duration::from_secs(15);

fn ns(d: Duration) -> f64 {
    d.as_nanos() as f64
}

fn key(i: usize) -> u8 {
    b'a' + u8::try_from(i % 26).unwrap_or(0)
}

fn canonical(variant: Variant) -> bool {
    variant == Variant::HELD
}

fn floor_sample(floor: Floor, label: &str, i: usize, value: f64, unit: Unit) -> Sample {
    Sample::new(
        &format!("floor:{}", floor.name()),
        label,
        floor.name(),
        i,
        value,
        unit,
    )
}

fn round(i: usize, n: usize) -> Vec<usize> {
    if i.is_multiple_of(2) {
        (0..n).collect()
    } else {
        (0..n).rev().collect()
    }
}

fn p50_us(v: &[f64]) -> Option<f64> {
    crate::stats::summarize(v).map(|s| s.p50 / 1e3)
}

pub fn pause(h: &Harness, rigs: &[&Rig], keys: usize, tag: Tag) -> io::Result<Vec<Vec<f64>>> {
    let mut panes = Vec::with_capacity(rigs.len());
    for rig in rigs {
        panes.push(rig.echo_pane("pause")?);
    }
    let mut out = vec![Vec::with_capacity(keys); rigs.len()];
    for i in 0..keys {
        for k in round(i, rigs.len()) {
            let (rig, (_, pane, sub)) = (rigs[k], &panes[k]);
            thread::sleep(PAUSE);
            drain(&sub.rx, Duration::ZERO);
            let b = key(i);
            let t0 = Instant::now();
            let sent = rig.ctl().send_keys(*pane, &[b]).is_ok();
            let echo = wait_byte(&sub.rx, b, Duration::from_secs(5));
            let value = echo.map_or(f64::NAN, |t| ns(t.saturating_duration_since(t0)));
            out[k].push(value);
            let mut s = Sample::new("pause", &rig.label, "first-echo", i, value, Unit::Ns)
                .ok(sent && echo.is_some())
                .detail(format!(
                    "full chain after a {} ms pause, interleaved with {} other variant(s); journal.sync {}",
                    PAUSE.as_millis(),
                    rigs.len() - 1,
                    journal_variant_label(rig.variant.journal)
                ));
            if canonical(rig.variant) && tag == Tag::Cells {
                s = s.cell(Cell::new(Case::C4, Metric::EchoPause));
            }
            tag.emit(h, s);
            if rig.variant.journal == JournalSync::PageCache && tag == Tag::Cells {
                h.emit(floor_sample(
                    Floor::PageCachePause,
                    &rig.label,
                    i,
                    value,
                    Unit::Ns,
                ));
            }
        }
    }
    for (rig, (sid, _, sub)) in rigs.iter().zip(panes) {
        drop(sub);
        rig.kill(sid);
    }
    for (rig, v) in rigs.iter().zip(&out) {
        h.log(&format!(
            "{} pause: {} keys, p50 {:?} us",
            rig.label,
            v.len(),
            p50_us(v)
        ));
    }
    Ok(out)
}

pub struct StandaloneHolder {
    child: Child,
    pub pid: i32,
    pub socket: PathBuf,
    pub probes: PathBuf,
    pub spelled: String,
}

impl StandaloneHolder {
    fn spawn(h: &Harness, tag: &str, sync: JournalSync, legacy: bool) -> io::Result<Self> {
        let iso = h.iso().join(format!("hop-{tag}"));
        let _ = fs::remove_dir_all(&iso);
        let probes = iso.join("probes");
        fs::create_dir_all(&probes)?;
        let socket = PathBuf::from("run").join(format!("hop-{tag}.sock"));
        let bounds = JournalBounds {
            sync: if legacy {
                JournalSync::from_legacy_interval_ms(PAGE_CACHE_LEGACY_MS)
            } else {
                sync
            },
            ..JournalBounds::default()
        };
        let args = HoldArgs {
            pane_dir: iso.join("pane"),
            socket: socket.clone(),
            cols: COLS,
            rows: ROWS,
            cwd: None,
            resurrected: false,
            bounds,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), ECHO_SCRIPT.into()],
        };
        let hold_argv = args.to_argv();
        let spelled = hold_argv
            .iter()
            .skip_while(|a| *a != "--max-bytes")
            .take_while(|a| *a != "--")
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let log = File::create(
            h.settings
                .root
                .join("logs")
                .join(format!("holder-hop-{tag}.log")),
        )?;
        let child = Command::new(&h.settings.tear_bin)
            .arg("hold")
            .args(&hold_argv)
            .current_dir(&h.settings.root)
            .env_clear()
            .envs(isolation::env_for(&iso, &h.settings.path_env)?)
            .env(tear_types::probe_env::DUMP, &probes)
            .env(tear_types::probe_env::FAULTS, &h.settings.faults)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()?;
        let pid = i32::try_from(child.id()).unwrap_or(-1);
        h.record_pid(pid, &format!("standalone holder {tag}"));
        let mut holder = Self {
            child,
            pid,
            socket: h.settings.root.join(socket),
            probes,
            spelled,
        };
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if UnixStream::connect(&holder.socket).is_ok() {
                return Ok(holder);
            }
            if let Some(st) = holder.child.try_wait()? {
                return Err(io::Error::other(format!(
                    "the standalone holder exited {st} before it answered ({})",
                    holder.spelled
                )));
            }
            if Instant::now() > until {
                holder.kill();
                return Err(io::Error::other("the standalone holder never answered"));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn start(h: &Harness, tag: &str, sync: JournalSync) -> io::Result<Self> {
        match Self::spawn(h, tag, sync, false) {
            Ok(holder) => Ok(holder),
            Err(e) if sync == JournalSync::PageCache => {
                h.log(&format!(
                    "hop {tag}: the holder refused the page_cache spelling ({e}); a holder before R17 is spelled --fsync-ms {PAGE_CACHE_LEGACY_MS}, which flushes only at 1 MiB unsynced"
                ));
                Self::spawn(h, tag, sync, true)
            }
            Err(e) => Err(e),
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn end(mut self) -> io::Result<()> {
        if let Ok(mut s) = UnixStream::connect(&self.socket) {
            let _ = write_to_holder(&mut s, &ToHolder::Hello { proto: PROTO });
            let _ = write_to_holder(&mut s, &ToHolder::End);
        }
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.kill();
        Err(io::Error::other("the standalone holder ignored End"))
    }
}

struct RawHolder {
    s: UnixStream,
    r: BufReader<UnixStream>,
    next: u64,
}

impl RawHolder {
    fn attach(socket: &Path) -> io::Result<Self> {
        let s = UnixStream::connect(socket)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut raw = Self {
            r: BufReader::new(s.try_clone()?),
            s,
            next: 0,
        };
        write_to_holder(&mut raw.s, &ToHolder::Hello { proto: PROTO })?;
        match read_from_holder(&mut raw.r)? {
            FromHolder::Hello { .. } => {}
            other => {
                return Err(io::Error::other(format!("expected Hello, got {other:?}")));
            }
        }
        write_to_holder(
            &mut raw.s,
            &ToHolder::Attach {
                from: 0,
                incarnation: Some(1),
            },
        )?;
        Ok(raw)
    }

    fn until(&mut self, found: impl Fn(&[u8]) -> bool, within: Duration) -> io::Result<Instant> {
        let deadline = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no echo"));
            }
            self.s.set_read_timeout(Some(left))?;
            match read_from_holder(&mut self.r)? {
                FromHolder::Bytes { at, data } => {
                    let end = at + data.len() as u64;
                    if end <= self.next {
                        continue;
                    }
                    let skip = usize::try_from(self.next.saturating_sub(at)).unwrap_or(0);
                    self.next = end;
                    seen.extend_from_slice(&data[skip.min(data.len())..]);
                    if found(&seen) {
                        return Ok(Instant::now());
                    }
                }
                FromHolder::Exited { .. } => return Err(io::Error::other("the shell exited")),
                _ => {}
            }
        }
    }
}

fn hop_name(variant: Variant, tag: Tag) -> String {
    let label = journal_variant_label(variant.journal);
    match tag {
        Tag::Cells => label,
        Tag::Control(c) => format!("{}-{label}", c.name()),
    }
}

fn hop_keys(raws: &mut [RawHolder], keys: usize) -> io::Result<Vec<Vec<f64>>> {
    for raw in raws.iter_mut() {
        raw.until(
            |b| b.windows(5).any(|w| w == b"READY"),
            Duration::from_secs(10),
        )?;
    }
    let mut out = vec![Vec::with_capacity(keys); raws.len()];
    for i in 0..keys {
        for k in round(i, raws.len()) {
            let raw = &mut raws[k];
            thread::sleep(PAUSE);
            let b = key(i);
            let t0 = Instant::now();
            write_to_holder(&mut raw.s, &ToHolder::Write(vec![b]))?;
            let value = raw
                .until(|seen| seen.contains(&b), Duration::from_secs(5))
                .map_or(f64::NAN, |t| ns(t.saturating_duration_since(t0)));
            out[k].push(value);
        }
    }
    Ok(out)
}

pub fn hop(h: &Harness, variants: &[Variant], keys: usize, tag: Tag) -> io::Result<Vec<Vec<f64>>> {
    let mut holders = Vec::with_capacity(variants.len());
    for v in variants {
        match StandaloneHolder::start(h, &hop_name(*v, tag), v.journal) {
            Ok(holder) => holders.push(holder),
            Err(e) => {
                for holder in holders {
                    let _ = holder.end();
                }
                return Err(e);
            }
        }
    }
    let res = holders
        .iter()
        .map(|holder| RawHolder::attach(&holder.socket))
        .collect::<io::Result<Vec<_>>>()
        .and_then(|mut raws| hop_keys(&mut raws, keys));
    let spelled: Vec<String> = holders.iter().map(|x| x.spelled.clone()).collect();
    let probes: Vec<PathBuf> = holders.iter().map(|x| x.probes.clone()).collect();
    let ended: io::Result<Vec<()>> = holders.into_iter().map(StandaloneHolder::end).collect();
    let out = res?;
    ended?;
    for (k, v) in variants.iter().enumerate() {
        let name = hop_name(*v, tag);
        for (i, value) in out[k].iter().enumerate() {
            let mut s = Sample::new("hop", &name, "first-echo", i, *value, Unit::Ns)
                .ok(value.is_finite())
                .detail(format!(
                    "holder hop only, raw holder protocol, after a {} ms pause, interleaved with {} other holder(s); spawned with {}",
                    PAUSE.as_millis(),
                    variants.len() - 1,
                    spelled[k]
                ));
            if v.journal == Variant::HELD.journal && tag == Tag::Cells {
                s = s.cell(Cell::new(Case::C4, Metric::EchoPauseHop));
            }
            tag.emit(h, s);
            if v.journal == JournalSync::PageCache && tag == Tag::Cells {
                h.emit(floor_sample(
                    Floor::PageCacheHop,
                    &name,
                    i,
                    *value,
                    Unit::Ns,
                ));
            }
        }
        for (role, pid, line) in super::read_probe_dumps(&probes[k]) {
            let mut cols = line.split('\t');
            if let (Some(kind), Some(n), Some(val)) = (cols.next(), cols.next(), cols.next()) {
                let _ = h.receipt.probe(
                    &format!("hop-{name}:{role}"),
                    &pid,
                    kind,
                    n,
                    val.parse().unwrap_or(0),
                );
            }
        }
        h.log(&format!(
            "hop {name}: {} keys, p50 {:?} us ({})",
            out[k].len(),
            p50_us(&out[k]),
            spelled[k]
        ));
    }
    Ok(out)
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HolderFlushes {
    pub syncs_in_append: u64,
    pub unlinks_in_append: u64,
    pub syncs: u64,
    pub unlinks: u64,
    pub journaled: u64,
}

impl HolderFlushes {
    #[must_use]
    pub const fn on_the_byte_path(self) -> u64 {
        self.syncs_in_append + self.unlinks_in_append
    }

    #[must_use]
    pub fn sample(self, label: &str, flood: bool) -> Sample {
        Sample::new(
            "flushes",
            label,
            "byte-path-flushes-and-unlinks",
            0,
            self.on_the_byte_path() as f64,
            Unit::Count,
        )
        .detail(format!(
            "holder counters: {} flushes and {} unlinks on the byte path, {} flushes and {} unlinks by the journal's own calls; {} B journaled ({}{FLUSH_KEYS} keys at 100/s)",
            self.syncs_in_append,
            self.unlinks_in_append,
            self.syncs,
            self.unlinks,
            self.journaled,
            if flood { "a 64 MiB flood, then " } else { "" }
        ))
    }
}

fn holder_of(h: &Harness, d: &Daemon, pane: PaneId) -> Option<i32> {
    let want = pane.to_string();
    d.holders(h)
        .into_iter()
        .find(|p| {
            procs::holder_pane_dir(&p.cmd)
                .and_then(Path::file_name)
                .is_some_and(|n| n.to_string_lossy() == want)
        })
        .map(|p| p.pid)
}

fn holder_dump(dir: &Path, pid: i32) -> Option<HolderFlushes> {
    let body = fs::read_to_string(dir.join(format!("holder-{pid}.tsv"))).ok()?;
    let mut out = HolderFlushes::default();
    for line in body.lines().skip(1) {
        let mut cols = line.split('\t');
        let (Some("counter"), Some(name), Some(v)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let v: u64 = v.parse().unwrap_or(0);
        match name {
            "journal-syncs-in-append" => out.syncs_in_append = v,
            "journal-unlinks-in-append" => out.unlinks_in_append = v,
            "journal-syncs" => out.syncs = v,
            "journal-unlinks" => out.unlinks = v,
            _ => {}
        }
    }
    Some(out)
}

pub fn flushes(
    h: &Harness,
    d: &Daemon,
    rig: &Rig,
    flood: bool,
    tag: Tag,
) -> io::Result<HolderFlushes> {
    let before = d.journal_bytes();
    let (sid, pane) = if flood {
        let file = h.files().join("flood_64m.txt");
        let size = files::log_file(&file, super::cases::FLOOD_BYTES)?;
        let (sid, pane) = rig.new_pane(
            "flushes",
            FLOOD_SCRIPT,
            &[file.to_string_lossy().into_owned()],
        )?;
        rig.wait_text(pane, "READY", Duration::from_secs(10))?;
        let sub = rig.subscribe(pane)?;
        drain(&sub.rx, Duration::from_millis(150));
        rig.ctl()
            .send_keys(pane, b"g")
            .map_err(|e| io::Error::other(format!("trigger: {e}")))?;
        let mut got = 0u64;
        while got < size {
            match sub.rx.recv_timeout(Duration::from_secs(60)) {
                Ok((_, v)) => got += v.len() as u64,
                Err(_) => return Err(io::Error::other(format!("flood stalled at {got}/{size}"))),
            }
        }
        (sid, pane)
    } else {
        let (sid, pane, sub) = rig.echo_pane("flushes")?;
        drop(sub);
        (sid, pane)
    };
    let sub = rig.subscribe(pane)?;
    drain(&sub.rx, Duration::from_millis(150));
    let start = Instant::now();
    for i in 0..FLUSH_KEYS {
        let at = start + KEY_PERIOD * u32::try_from(i).unwrap_or(u32::MAX);
        thread::sleep(at.saturating_duration_since(Instant::now()));
        let _ = rig.ctl().send_keys(pane, &[key(i)]);
    }
    let _ = wait_byte(&sub.rx, key(FLUSH_KEYS - 1), Duration::from_secs(10));
    drop(sub);
    let journaled = d.journal_bytes().saturating_sub(before);
    let pid = holder_of(h, d, pane)
        .ok_or_else(|| io::Error::other("the pane's holder is not running"))?;
    rig.kill(sid);
    let dir = d.iso.join("probes");
    let until = Instant::now() + DUMP_WAIT;
    let counts = loop {
        if let Some(c) = holder_dump(&dir, pid) {
            break c;
        }
        if Instant::now() > until {
            return Err(io::Error::other(format!(
                "holder {pid} wrote no probe dump: its tear has no bench-probes"
            )));
        }
        thread::sleep(Duration::from_millis(50));
    };
    let counts = HolderFlushes {
        journaled,
        ..counts
    };
    let mut s = counts.sample(&rig.label, flood);
    if canonical(rig.variant) && tag == Tag::Cells {
        s = s.cell(Cell::new(Case::C4, Metric::Flushes));
    }
    tag.emit(h, s);
    h.log(&format!("{} flushes: {counts:?}", rig.label));
    Ok(counts)
}
