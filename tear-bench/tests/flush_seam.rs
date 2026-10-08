use std::path::{Path, PathBuf};

const SEAM: &str = "sync.rs";
const NEEDLES: [&str; 6] = [
    concat!("sync", "_data("),
    concat!("sync", "_all("),
    concat!("fs", "ync("),
    concat!("fdata", "sync("),
    concat!("F_FULL", "FSYNC"),
    concat!("F_BARRIER", "FSYNC"),
];
const UNLINK: &str = concat!("remove", "_file(");
const SEGMENT_OWNERS: [&str; 2] = ["makimono/src/journal.rs", "makimono/src/syncer.rs"];

fn calls_std_flush(body: &str) -> Option<&'static str> {
    NEEDLES.into_iter().find(|n| body.contains(n))
}

fn sources(root: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_flush_in_the_durable_store_and_the_holder_names_its_guarantee() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for c in ["makimono", "tamotsu"] {
        sources(&workspace.join(c).join("src"), &mut files);
    }
    assert!(
        files.iter().any(|p| p.ends_with("makimono/src/journal.rs"))
            && files.iter().any(|p| p.ends_with("tamotsu/src/holder.rs")),
        "the scan did not reach the journal and the holder: {files:?}"
    );
    let found: Vec<String> = files
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) != Some(SEAM))
        .filter_map(|p| {
            let body = std::fs::read_to_string(p).unwrap();
            calls_std_flush(&body).map(|n| format!("{} calls {n}", p.display()))
        })
        .collect();
    assert!(
        found.is_empty(),
        "a flush outside makimono::sync names no guarantee — std's sync_data is F_FULLFSYNC on Apple and fdatasync elsewhere: {found:?}"
    );
}

#[test]
fn every_unlink_of_a_journal_segment_goes_through_the_seam() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let found: Vec<&str> = SEGMENT_OWNERS
        .into_iter()
        .filter(|f| {
            std::fs::read_to_string(workspace.join(f))
                .unwrap()
                .contains(UNLINK)
        })
        .collect();
    assert!(
        found.is_empty(),
        "an unlink outside makimono::sync::unlink is invisible to the byte-path counter: {found:?}"
    );
}

#[test]
fn the_matcher_sees_every_flush_primitive() {
    for (call, needle) in [
        (concat!("nix::unistd::", "fs", "ync(fd)"), NEEDLES[2]),
        (concat!("nix::unistd::", "fdata", "sync(fd)"), NEEDLES[3]),
        (concat!("FcntlArg::", "F_FULL", "FSYNC"), NEEDLES[4]),
        (concat!("FcntlArg::", "F_BARRIER", "FSYNC"), NEEDLES[5]),
    ] {
        assert_eq!(calls_std_flush(call), Some(needle), "{call}");
    }
    assert_eq!(calls_std_flush(concat!("--", "fsync-ms")), None);
}

#[test]
fn the_matcher_sees_both_std_flushes() {
    assert_eq!(
        calls_std_flush(concat!("f.", "sync", "_data()?;")),
        Some(NEEDLES[0])
    );
    assert_eq!(
        calls_std_flush(concat!(
            "f.write_all(b).and_then(|()| f.",
            "sync",
            "_all())"
        )),
        Some(NEEDLES[1])
    );
    assert_eq!(calls_std_flush("makimono::sync::flush(&f, g)"), None);
}
