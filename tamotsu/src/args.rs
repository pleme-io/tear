use std::num::NonZeroU64;
use std::path::PathBuf;

use makimono::{Guarantee, JournalBounds, JournalSync};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldArgs {
    pub pane_dir: PathBuf,
    pub socket: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub cwd: Option<String>,
    pub resurrected: bool,
    pub bounds: JournalBounds,
    pub program: String,
    pub args: Vec<String>,
}

impl HoldArgs {
    #[must_use]
    pub fn to_argv(&self) -> Vec<String> {
        let mut v = vec![
            "--pane-dir".into(),
            self.pane_dir.to_string_lossy().into_owned(),
            "--socket".into(),
            self.socket.to_string_lossy().into_owned(),
            "--cols".into(),
            self.cols.to_string(),
            "--rows".into(),
            self.rows.to_string(),
            "--max-bytes".into(),
            self.bounds.max_bytes.to_string(),
            "--segment-bytes".into(),
            self.bounds.segment_bytes.to_string(),
        ];
        if let Some(ms) = self.bounds.sync.legacy_interval_ms() {
            v.push("--fsync-ms".into());
            v.push(ms.to_string());
        } else {
            v.push("--sync".into());
            v.push(sync_arg(self.bounds.sync));
        }
        if let Some(cwd) = &self.cwd {
            v.push("--cwd".into());
            v.push(cwd.clone());
        }
        if self.resurrected {
            v.push("--resurrected".into());
        }
        v.push("--".into());
        v.push(self.program.clone());
        v.extend(self.args.iter().cloned());
        v
    }

    pub fn parse(argv: &[String]) -> anyhow::Result<Self> {
        let mut pane_dir = None;
        let mut socket = None;
        let mut cols = 80;
        let mut rows = 24;
        let mut cwd = None;
        let mut resurrected = false;
        let mut bounds = JournalBounds::default();
        let mut it = argv.iter();
        let mut rest: Vec<String> = Vec::new();
        while let Some(a) = it.next() {
            let mut value = |name: &str| {
                it.next()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{name} needs a value"))
            };
            match a.as_str() {
                "--pane-dir" => pane_dir = Some(PathBuf::from(value("--pane-dir")?)),
                "--socket" => socket = Some(PathBuf::from(value("--socket")?)),
                "--cols" => cols = value("--cols")?.parse()?,
                "--rows" => rows = value("--rows")?.parse()?,
                "--cwd" => cwd = Some(value("--cwd")?),
                "--max-bytes" => bounds.max_bytes = value("--max-bytes")?.parse()?,
                "--segment-bytes" => bounds.segment_bytes = value("--segment-bytes")?.parse()?,
                "--fsync-ms" => {
                    bounds.sync =
                        JournalSync::from_legacy_interval_ms(value("--fsync-ms")?.parse()?);
                }
                "--sync" => bounds.sync = parse_sync(&value("--sync")?)?,
                "--resurrected" => resurrected = true,
                "--" => {
                    rest = it.cloned().collect();
                    break;
                }
                other => anyhow::bail!("unknown argument `{other}`"),
            }
        }
        let mut rest = rest.into_iter();
        let program = rest
            .next()
            .ok_or_else(|| anyhow::anyhow!("no program after `--`"))?;
        Ok(Self {
            pane_dir: pane_dir.ok_or_else(|| anyhow::anyhow!("--pane-dir is required"))?,
            socket: socket.ok_or_else(|| anyhow::anyhow!("--socket is required"))?,
            cols,
            rows,
            cwd,
            resurrected,
            bounds,
            program,
            args: rest.collect(),
        })
    }
}

#[must_use]
pub fn sync_arg(sync: JournalSync) -> String {
    match sync {
        JournalSync::PageCache => "page_cache".into(),
        JournalSync::GroupCommit {
            guarantee,
            interval_ms,
            max_unsynced_bytes,
        } => format!(
            "group_commit:{}:{}:{}",
            guarantee.name(),
            interval_ms.get(),
            max_unsynced_bytes.get()
        ),
        JournalSync::WriteAhead { guarantee } => format!("write_ahead:{}", guarantee.name()),
    }
}

pub fn parse_sync(arg: &str) -> anyhow::Result<JournalSync> {
    let guarantee = |g: &str| {
        Guarantee::parse(g).ok_or_else(|| anyhow::anyhow!("--sync: no guarantee named `{g}`"))
    };
    let nonzero = |n: &str| {
        n.parse::<NonZeroU64>()
            .map_err(|e| anyhow::anyhow!("--sync: `{n}` is not a non-zero count ({e})"))
    };
    match arg.split(':').collect::<Vec<_>>().as_slice() {
        ["page_cache"] => Ok(JournalSync::PageCache),
        ["write_ahead", g] => Ok(JournalSync::WriteAhead {
            guarantee: guarantee(g)?,
        }),
        ["group_commit", g, interval, max] => Ok(JournalSync::GroupCommit {
            guarantee: guarantee(g)?,
            interval_ms: nonzero(interval)?,
            max_unsynced_bytes: nonzero(max)?,
        }),
        _ => anyhow::bail!(
            "--sync `{arg}`: page_cache, write_ahead:<guarantee> or group_commit:<guarantee>:<ms>:<bytes>"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> HoldArgs {
        HoldArgs {
            pane_dir: "/s/panes/p".into(),
            socket: "/r/h/p.sock".into(),
            cols: 132,
            rows: 43,
            cwd: Some("/home/x/code".into()),
            resurrected: true,
            bounds: JournalBounds {
                max_bytes: 1 << 20,
                segment_bytes: 1 << 16,
                sync: JournalSync::from_legacy_interval_ms(250),
            },
            program: "/bin/zsh".into(),
            args: vec!["-l".into(), "--".into(), "--cols".into()],
        }
    }

    #[test]
    fn argv_round_trips_including_hyphenated_child_args() {
        let a = sample();
        assert_eq!(HoldArgs::parse(&a.to_argv()).unwrap(), a);
        let mut b = sample();
        b.cwd = None;
        b.resurrected = false;
        b.args.clear();
        assert_eq!(HoldArgs::parse(&b.to_argv()).unwrap(), b);
    }

    #[test]
    fn every_sync_policy_round_trips_and_a_legacy_one_keeps_the_legacy_flag() {
        let nz = |n: u64| NonZeroU64::new(n).unwrap();
        let mut policies = vec![
            JournalSync::PageCache,
            JournalSync::default(),
            JournalSync::from_legacy_interval_ms(0),
            JournalSync::from_legacy_interval_ms(86_400_000),
        ];
        for g in Guarantee::ALL {
            policies.push(JournalSync::WriteAhead { guarantee: g });
            policies.push(JournalSync::GroupCommit {
                guarantee: g,
                interval_ms: nz(250),
                max_unsynced_bytes: nz(4096),
            });
        }
        for sync in policies {
            let mut a = sample();
            a.bounds.sync = sync;
            let argv = a.to_argv();
            assert_eq!(HoldArgs::parse(&argv).unwrap(), a, "{argv:?}");
            assert_eq!(
                argv.iter().any(|x| x == "--fsync-ms"),
                sync.legacy_interval_ms().is_some(),
                "a holder before R17 parses every legacy policy: {argv:?}"
            );
            assert_eq!(parse_sync(&sync_arg(sync)).unwrap(), sync);
        }
    }

    #[test]
    fn a_holder_before_r17_spawn_line_still_parses() {
        let argv: Vec<String> = [
            "--pane-dir",
            "/p",
            "--socket",
            "/s",
            "--cols",
            "80",
            "--rows",
            "24",
            "--max-bytes",
            "67108864",
            "--segment-bytes",
            "4194304",
            "--fsync-ms",
            "1000",
            "--",
            "/bin/sh",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        assert_eq!(
            HoldArgs::parse(&argv).unwrap().bounds.sync,
            JournalSync::default()
        );
    }

    #[test]
    fn a_zero_or_unknown_sync_is_refused() {
        for bad in [
            "group_commit:persisted:0:1",
            "group_commit:persisted:1:0",
            "write_ahead:everything",
            "fsync",
        ] {
            assert!(parse_sync(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn missing_required_fields_are_refused() {
        assert!(HoldArgs::parse(&["--".into(), "/bin/sh".into()]).is_err());
        assert!(
            HoldArgs::parse(&[
                "--pane-dir".into(),
                "/x".into(),
                "--socket".into(),
                "/y".into()
            ])
            .is_err()
        );
        assert!(HoldArgs::parse(&["--bogus".into()]).is_err());
    }
}
