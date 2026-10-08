use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

#[derive(
    Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Guarantee {
    #[default]
    Persisted,
    Ordered,
    HandedToDevice,
}

impl Guarantee {
    pub const ALL: [Guarantee; 3] = [
        Guarantee::Persisted,
        Guarantee::Ordered,
        Guarantee::HandedToDevice,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Guarantee::Persisted => "persisted",
            Guarantee::Ordered => "ordered",
            Guarantee::HandedToDevice => "handed_to_device",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Guarantee::ALL.into_iter().find(|g| g.name() == s)
    }
}

pub const DEFAULT_INTERVAL_MS: NonZeroU64 = NonZeroU64::new(1_000).unwrap();
pub const DEFAULT_MAX_UNSYNCED_BYTES: NonZeroU64 = NonZeroU64::new(1024 * 1024).unwrap();

const fn default_interval_ms() -> NonZeroU64 {
    DEFAULT_INTERVAL_MS
}

const fn default_max_unsynced_bytes() -> NonZeroU64 {
    DEFAULT_MAX_UNSYNCED_BYTES
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalSync {
    PageCache,
    GroupCommit {
        #[serde(default)]
        guarantee: Guarantee,
        #[serde(default = "default_interval_ms")]
        interval_ms: NonZeroU64,
        #[serde(default = "default_max_unsynced_bytes")]
        max_unsynced_bytes: NonZeroU64,
    },
    WriteAhead {
        #[serde(default)]
        guarantee: Guarantee,
    },
}

impl Default for JournalSync {
    fn default() -> Self {
        JournalSync::GroupCommit {
            guarantee: Guarantee::Persisted,
            interval_ms: DEFAULT_INTERVAL_MS,
            max_unsynced_bytes: DEFAULT_MAX_UNSYNCED_BYTES,
        }
    }
}

impl JournalSync {
    #[must_use]
    pub const fn from_legacy_interval_ms(interval_ms: u64) -> Self {
        match NonZeroU64::new(interval_ms) {
            None => JournalSync::WriteAhead {
                guarantee: Guarantee::Persisted,
            },
            Some(interval_ms) => JournalSync::GroupCommit {
                guarantee: Guarantee::Persisted,
                interval_ms,
                max_unsynced_bytes: DEFAULT_MAX_UNSYNCED_BYTES,
            },
        }
    }

    #[must_use]
    pub const fn legacy_interval_ms(self) -> Option<u64> {
        match self {
            JournalSync::WriteAhead {
                guarantee: Guarantee::Persisted,
            } => Some(0),
            JournalSync::GroupCommit {
                guarantee: Guarantee::Persisted,
                interval_ms,
                max_unsynced_bytes,
            } if max_unsynced_bytes.get() == DEFAULT_MAX_UNSYNCED_BYTES.get() => {
                Some(interval_ms.get())
            }
            _ => None,
        }
    }

    #[must_use]
    pub const fn guarantee(self) -> Option<Guarantee> {
        match self {
            JournalSync::PageCache => None,
            JournalSync::GroupCommit { guarantee, .. } | JournalSync::WriteAhead { guarantee } => {
                Some(guarantee)
            }
        }
    }

    #[must_use]
    pub const fn flushes_before_forwarding(self) -> bool {
        matches!(self, JournalSync::WriteAhead { .. })
    }

    #[must_use]
    pub fn label(self) -> String {
        match self {
            JournalSync::PageCache => "page-cache".into(),
            JournalSync::GroupCommit {
                guarantee,
                interval_ms,
                max_unsynced_bytes,
            } => format!(
                "group-commit-{}-{}ms-{}b",
                guarantee.name(),
                interval_ms.get(),
                max_unsynced_bytes.get()
            ),
            JournalSync::WriteAhead { guarantee } => {
                format!("write-ahead-{}", guarantee.name())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nz(n: u64) -> NonZeroU64 {
        NonZeroU64::new(n).unwrap()
    }

    #[test]
    fn the_default_is_group_commit_persisted_every_second_or_mebibyte() {
        assert_eq!(
            JournalSync::default(),
            JournalSync::GroupCommit {
                guarantee: Guarantee::Persisted,
                interval_ms: nz(1_000),
                max_unsynced_bytes: nz(1_048_576),
            }
        );
        assert_eq!(JournalSync::default().legacy_interval_ms(), Some(1_000));
    }

    #[test]
    fn the_legacy_interval_maps_zero_to_write_ahead_and_n_to_group_commit() {
        assert_eq!(
            JournalSync::from_legacy_interval_ms(0),
            JournalSync::WriteAhead {
                guarantee: Guarantee::Persisted
            }
        );
        assert_eq!(
            JournalSync::from_legacy_interval_ms(250),
            JournalSync::GroupCommit {
                guarantee: Guarantee::Persisted,
                interval_ms: nz(250),
                max_unsynced_bytes: DEFAULT_MAX_UNSYNCED_BYTES,
            }
        );
        for ms in [0, 1, 250, 1_000, 86_400_000] {
            assert_eq!(
                JournalSync::from_legacy_interval_ms(ms).legacy_interval_ms(),
                Some(ms)
            );
        }
    }

    #[test]
    fn only_a_persisted_policy_with_the_default_bound_has_a_legacy_spelling() {
        let unspellable = [
            JournalSync::PageCache,
            JournalSync::WriteAhead {
                guarantee: Guarantee::Ordered,
            },
            JournalSync::GroupCommit {
                guarantee: Guarantee::HandedToDevice,
                interval_ms: nz(1_000),
                max_unsynced_bytes: DEFAULT_MAX_UNSYNCED_BYTES,
            },
            JournalSync::GroupCommit {
                guarantee: Guarantee::Persisted,
                interval_ms: nz(1_000),
                max_unsynced_bytes: nz(4096),
            },
        ];
        for s in unspellable {
            assert_eq!(s.legacy_interval_ms(), None, "{s:?}");
        }
    }

    #[test]
    fn only_write_ahead_flushes_before_forwarding() {
        assert!(
            JournalSync::WriteAhead {
                guarantee: Guarantee::Ordered
            }
            .flushes_before_forwarding()
        );
        assert!(!JournalSync::default().flushes_before_forwarding());
        assert!(!JournalSync::PageCache.flushes_before_forwarding());
        assert_eq!(JournalSync::PageCache.guarantee(), None);
    }

    #[test]
    fn the_json_form_round_trips_and_fills_defaults() {
        for s in [
            JournalSync::PageCache,
            JournalSync::default(),
            JournalSync::WriteAhead {
                guarantee: Guarantee::HandedToDevice,
            },
        ] {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<JournalSync>(&json).unwrap(), s);
        }
        assert_eq!(
            serde_json::from_str::<JournalSync>(r#"{"kind":"group_commit"}"#).unwrap(),
            JournalSync::default()
        );
        assert_eq!(
            serde_json::from_str::<JournalSync>(r#"{"kind":"write_ahead"}"#).unwrap(),
            JournalSync::WriteAhead {
                guarantee: Guarantee::Persisted
            }
        );
    }

    #[test]
    fn a_zero_interval_or_bound_is_refused_at_parse_time() {
        for json in [
            r#"{"kind":"group_commit","interval_ms":0}"#,
            r#"{"kind":"group_commit","max_unsynced_bytes":0}"#,
        ] {
            assert!(serde_json::from_str::<JournalSync>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn guarantee_names_round_trip() {
        for g in Guarantee::ALL {
            assert_eq!(Guarantee::parse(g.name()), Some(g));
            assert_eq!(
                serde_json::to_string(&g).unwrap(),
                format!("\"{}\"", g.name())
            );
        }
    }
}
