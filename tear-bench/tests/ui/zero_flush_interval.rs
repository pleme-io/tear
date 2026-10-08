use tear_types::journal_sync::{DEFAULT_MAX_UNSYNCED_BYTES, Guarantee, JournalSync};

fn main() {
    let _ = JournalSync::GroupCommit {
        guarantee: Guarantee::Persisted,
        interval_ms: 0,
        max_unsynced_bytes: DEFAULT_MAX_UNSYNCED_BYTES,
    };
}
