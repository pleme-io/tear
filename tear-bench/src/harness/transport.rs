use std::io;
use std::time::{Duration, Instant};

use tear_types::wire::socket::SocketRole;

use super::daemon::Options;
use super::{Harness, Tag, isolated_rig_with};
use crate::matrix::{Case, Cell, Metric, Remote, Variant, socket_case};
use crate::receipt::{Sample, Unit};
use crate::seam;

pub const SYSCALL_RPCS: usize = 1_000;
pub const IDLE_WINDOWS: usize = 20;
pub const IDLE_WINDOW: Duration = Duration::from_millis(500);
pub const IDLE_SETTLE: Duration = Duration::from_secs(1);
pub const HOLDER_DUMP_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SocketCount {
    pub role: SocketRole,
    pub seen: u64,
    pub under: u64,
}

impl SocketCount {
    #[must_use]
    pub fn cell(&self) -> Cell {
        Cell::new(socket_case(self.role), Metric::Sockets)
    }

    #[must_use]
    pub fn value(&self) -> f64 {
        if self.seen == 0 {
            1.0
        } else {
            self.under as f64
        }
    }

    #[must_use]
    pub fn sample(&self, bench: &str, variant: &str) -> Sample {
        Sample::new(
            bench,
            variant,
            self.role.name(),
            0,
            self.value(),
            Unit::Count,
        )
        .ok(self.seen > 0)
        .cell(self.cell())
        .detail(if self.seen == 0 {
            format!(
                "no {} socket was observed: counted as one under the profile",
                self.role.name()
            )
        } else {
            format!(
                "{} of {} {} sockets read under the profile",
                self.under,
                self.seen,
                self.role.name()
            )
        })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Sweep {
    Uds,
    Tcp,
    All,
}

#[cfg(feature = "bench-probes")]
impl Sweep {
    const fn variants(self) -> &'static [Variant] {
        match self {
            Sweep::Uds => &[Variant::BOUND, Variant::HELD],
            Sweep::Tcp => &[Variant::TCP],
            Sweep::All => &[Variant::BOUND, Variant::HELD, Variant::TCP],
        }
    }

    const fn cases(self) -> &'static [Case] {
        match self {
            Sweep::Uds => &[Case::C2, Case::C4],
            Sweep::Tcp => &[Case::C6(Remote::Tcp)],
            Sweep::All => &[Case::C2, Case::C4, Case::C6(Remote::Tcp)],
        }
    }

    fn graded(self, role: SocketRole) -> bool {
        let case = socket_case(role);
        Cell::new(case, Metric::Sockets).budget().is_budgeted() && self.cases().contains(&case)
    }
}

#[cfg(feature = "bench-probes")]
fn parse_sockets(rows: &[(String, String)], into: &mut [SocketCount]) {
    use tear_types::probes::Reading;
    for (role, line) in rows {
        if role != "daemon" && role != "holder" {
            continue;
        }
        match Reading::parse_row(line) {
            Some(Reading::SocketsSeen(r, n)) => {
                into[r.index()].seen += n;
            }
            Some(Reading::SocketsUnder(r, n)) => {
                into[r.index()].under += n;
            }
            _ => {}
        }
    }
}

#[cfg(feature = "bench-probes")]
fn client_sockets() -> Vec<SocketCount> {
    SocketRole::all()
        .into_iter()
        .map(|role| {
            let (seen, under) = tear_types::probes::sockets(role);
            SocketCount { role, seen, under }
        })
        .collect()
}

#[cfg(feature = "bench-probes")]
fn holder_dumps(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |rd| {
        rd.flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("holder-"))
            .count()
    })
}

#[cfg(feature = "bench-probes")]
fn exercise(h: &Harness, d: &super::daemon::Daemon, rig: &super::rig::Rig) -> io::Result<()> {
    let (sid, pane, sub) = rig.echo_pane("sockets")?;
    for _ in 0..20 {
        rig.ctl()
            .get_pane(pane)
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    drop(sub);
    rig.kill(sid);
    if d.variant.durability == tear_types::Durability::Held {
        let dir = d.iso.join("probes");
        let until = Instant::now() + HOLDER_DUMP_DEADLINE;
        while holder_dumps(&dir) < 2 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        h.log(&format!(
            "{}: {} holder probe dumps after the sessions ended",
            d.label,
            holder_dumps(&dir)
        ));
    }
    Ok(())
}

#[cfg(feature = "bench-probes")]
pub fn sockets(
    h: &Harness,
    bands: &mut Vec<String>,
    opts: &Options,
    sweep: Sweep,
) -> io::Result<Vec<SocketCount>> {
    let before = client_sockets();
    let mut counts: Vec<SocketCount> = SocketRole::all()
        .into_iter()
        .map(|role| SocketCount {
            role,
            seen: 0,
            under: 0,
        })
        .collect();
    for variant in sweep.variants() {
        let (mut d, rig) = isolated_rig_with(h, *variant, "gate-sockets", opts)?;
        if let Err(e) = d.band_matches(h) {
            bands.push(format!("{}: {e}", d.label));
        }
        let res = exercise(h, &d, &rig);
        rig.kill_all();
        drop(rig);
        d.stop(h);
        res?;
        if d.daemon_dump_rows == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "daemon {} wrote no probe dump: its build has no bench-probes",
                    d.label
                ),
            ));
        }
        parse_sockets(&d.probe_rows, &mut counts);
    }
    for (c, (now, was)) in counts
        .iter_mut()
        .zip(client_sockets().iter().zip(before.iter()))
    {
        c.seen += now.seen - was.seen;
        c.under += now.under - was.under;
    }
    Ok(counts
        .into_iter()
        .filter(|c| sweep.graded(c.role))
        .collect())
}

#[cfg(not(feature = "bench-probes"))]
pub fn sockets(
    _: &Harness,
    _: &mut Vec<String>,
    _: &Options,
    _: Sweep,
) -> io::Result<Vec<SocketCount>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the sockets row reads getsockopt through bench-probes; this build has none",
    ))
}

pub fn emit_sockets(h: &Harness, tag: Tag, counts: &[SocketCount]) -> Vec<(Cell, f64)> {
    counts
        .iter()
        .map(|c| {
            tag.emit(h, c.sample("sockets", "profile"));
            (c.cell(), c.value())
        })
        .collect()
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Syscalls {
    pub requests: u64,
    pub reads: u64,
    pub writes: u64,
}

impl Syscalls {
    #[must_use]
    pub fn per_request(&self) -> f64 {
        if self.requests == 0 {
            f64::NAN
        } else {
            (self.reads + self.writes) as f64 / self.requests as f64
        }
    }

    #[must_use]
    pub fn sample(&self, bench: &str, variant: &str) -> Sample {
        Sample::new(
            bench,
            variant,
            "syscalls-per-request",
            0,
            self.per_request(),
            Unit::Ratio,
        )
        .ok(self.requests > 0)
        .cell(Cell::new(Case::C2, Metric::Syscalls))
        .detail(format!(
            "{} reads that returned bytes and {} writes over {} requests",
            self.reads, self.writes, self.requests
        ))
    }
}

#[cfg(feature = "bench-probes")]
fn parse_syscalls(rows: &[(String, String)]) -> Syscalls {
    use tear_types::probes::{Counter, Reading};
    let mut out = Syscalls {
        requests: 0,
        reads: 0,
        writes: 0,
    };
    for (role, line) in rows {
        if role != "daemon" {
            continue;
        }
        if let Some(Reading::Counter(c, n)) = Reading::parse_row(line) {
            match c {
                Counter::DaemonRpcRequests => out.requests += n,
                Counter::DaemonRpcReads => out.reads += n,
                Counter::DaemonRpcWrites => out.writes += n,
                _ => {}
            }
        }
    }
    out
}

#[cfg(feature = "bench-probes")]
pub fn syscalls(h: &Harness, bands: &mut Vec<String>, opts: &Options) -> io::Result<Syscalls> {
    let (mut d, rig) = isolated_rig_with(h, Variant::BOUND, "gate-syscalls", opts)?;
    if let Err(e) = d.band_matches(h) {
        bands.push(format!("{}: {e}", d.label));
    }
    let res = rig.echo_pane("syscalls").and_then(|(sid, pane, sub)| {
        for _ in 0..SYSCALL_RPCS {
            rig.ctl()
                .get_pane(pane)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        drop(sub);
        rig.kill(sid);
        Ok(())
    });
    rig.kill_all();
    drop(rig);
    d.stop(h);
    res?;
    if d.daemon_dump_rows == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the daemon wrote no probe dump: its build has no bench-probes",
        ));
    }
    Ok(parse_syscalls(&d.probe_rows))
}

#[cfg(not(feature = "bench-probes"))]
pub fn syscalls(_: &Harness, _: &mut Vec<String>, _: &Options) -> io::Result<Syscalls> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the syscalls row reads the daemon's counters through bench-probes; this build has none",
    ))
}

fn idle_rates(pid: i32) -> io::Result<Vec<f64>> {
    std::thread::sleep(IDLE_SETTLE);
    let read = || {
        seam::task(pid)
            .map(|t| t.context_switches)
            .ok_or_else(|| io::Error::other(format!("pid {pid}: task info unreadable")))
    };
    let mut rates = Vec::with_capacity(IDLE_WINDOWS);
    let mut last = read()?;
    let mut at = Instant::now();
    for _ in 0..IDLE_WINDOWS {
        std::thread::sleep(IDLE_WINDOW);
        let now = read()?;
        let dt = at.elapsed().as_secs_f64();
        rates.push(now.saturating_sub(last) as f64 / dt);
        last = now;
        at = Instant::now();
    }
    Ok(rates)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Idle {
    pub tcp: Vec<f64>,
    pub uds: Vec<f64>,
}

impl Idle {
    #[must_use]
    pub fn extra(&self) -> f64 {
        match (
            crate::stats::quantile(&self.tcp, 0.5),
            crate::stats::quantile(&self.uds, 0.5),
        ) {
            (Some(t), Some(u)) => t - u,
            _ => f64::NAN,
        }
    }

    pub fn emit(&self, h: &Harness, tag: Tag) -> Vec<(Cell, f64)> {
        for (name, rates) in [("tcp", &self.tcp), ("uds", &self.uds)] {
            for (i, r) in rates.iter().enumerate() {
                tag.emit(
                    h,
                    Sample::new(
                        "idle",
                        name,
                        "daemon-context-switches-per-second",
                        i,
                        *r,
                        Unit::Ratio,
                    ),
                );
            }
        }
        let cell = Cell::new(Case::C6(Remote::Tcp), Metric::IdleWakeups);
        let value = self.extra();
        tag.emit(
            h,
            Sample::new(
                "idle",
                "tcp-over-uds",
                "extra-wakeups-per-second",
                0,
                value,
                Unit::Ratio,
            )
            .cell(cell)
            .detail(format!(
                "an idle TCP daemon's context switches per second over an idle UDS daemon's, p50 of {IDLE_WINDOWS} windows of {} ms each: {:?} against {:?}",
                IDLE_WINDOW.as_millis(),
                crate::stats::quantile(&self.tcp, 0.5),
                crate::stats::quantile(&self.uds, 0.5)
            )),
        );
        vec![(cell, value)]
    }
}

pub fn idle(h: &Harness, bands: &mut Vec<String>, opts: &Options) -> io::Result<Idle> {
    let mut rates = Vec::new();
    for variant in [Variant::TCP, Variant::BOUND] {
        let (mut d, rig) = isolated_rig_with(h, variant, "gate-idle", opts)?;
        if let Err(e) = d.band_matches(h) {
            bands.push(format!("{}: {e}", d.label));
        }
        let res = idle_rates(d.pid);
        drop(rig);
        d.stop(h);
        rates.push(res?);
    }
    let uds = rates.pop().unwrap_or_default();
    let tcp = rates.pop().unwrap_or_default();
    Ok(Idle { tcp, uds })
}
