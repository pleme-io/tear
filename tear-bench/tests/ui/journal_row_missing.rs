use tear_types::journal_sync::JournalSync;

tear_bench::product_rows! {
    fn label(JournalSync) -> &'static str {
        JournalSync::PageCache => "page-cache",
        JournalSync::GroupCommit { .. } => "group-commit",
    }
}

fn main() {
    let _ = label(JournalSync::PageCache);
}
