use std::cell::Cell;
use std::fs::{self, File};
use std::io;
use std::marker::PhantomData;
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub use tear_types::journal_sync::{Guarantee, JournalSync};

static DOWNGRADE_NOTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static TALLY: Cell<BytePathTally> = const { Cell::new(BytePathTally { flushes: 0, unlinks: 0 }) };
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BytePathTally {
    pub flushes: u64,
    pub unlinks: u64,
}

#[must_use]
pub struct BytePath {
    entered: BytePathTally,
    thread: PhantomData<*const ()>,
}

impl BytePath {
    pub fn enter() -> Self {
        DEPTH.with(|d| d.set(d.get() + 1));
        Self {
            entered: TALLY.with(Cell::get),
            thread: PhantomData,
        }
    }

    pub fn seen(&self) -> BytePathTally {
        let now = TALLY.with(Cell::get);
        BytePathTally {
            flushes: now.flushes - self.entered.flushes,
            unlinks: now.unlinks - self.entered.unlinks,
        }
    }
}

impl Drop for BytePath {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

#[derive(Copy, Clone)]
enum Act {
    Flush,
    Unlink,
}

fn tally(act: Act) {
    if DEPTH.with(Cell::get) == 0 {
        return;
    }
    TALLY.with(|t| {
        let mut v = t.get();
        match act {
            Act::Flush => v.flushes += 1,
            Act::Unlink => v.unlinks += 1,
        }
        t.set(v);
    });
    match act {
        Act::Flush => {
            tear_types::probe!(JournalSyncsInAppend);
        }
        Act::Unlink => {
            tear_types::probe!(JournalUnlinksInAppend);
        }
    }
}

pub fn flush(file: &File, guarantee: Guarantee) -> io::Result<()> {
    tally(Act::Flush);
    primitive(file, guarantee)
}

pub fn flush_dir(dir: &Path, guarantee: Guarantee) -> io::Result<()> {
    #[cfg(test)]
    tests::tally_dir(dir);
    flush(&File::open(dir)?, guarantee)
}

pub fn unlink(path: &Path) -> io::Result<()> {
    tally(Act::Unlink);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[must_use]
pub const fn primitive_name(guarantee: Guarantee) -> &'static str {
    if cfg!(target_os = "macos") {
        match guarantee {
            Guarantee::Persisted => "F_FULLFSYNC",
            Guarantee::Ordered => "F_BARRIERFSYNC",
            Guarantee::HandedToDevice => "fsync",
        }
    } else {
        "fdatasync"
    }
}

fn note_once(what: &str) {
    if !DOWNGRADE_NOTED.swap(true, Ordering::Relaxed) {
        tracing::warn!("{what}");
        eprintln!("makimono: {what}");
    }
}

#[cfg(target_os = "macos")]
fn primitive(file: &File, guarantee: Guarantee) -> io::Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};
    let fd = file.as_fd();
    let asked = match guarantee {
        Guarantee::Persisted => fcntl(fd, FcntlArg::F_FULLFSYNC).map(drop),
        Guarantee::Ordered => fcntl(fd, FcntlArg::F_BARRIERFSYNC).map(drop),
        Guarantee::HandedToDevice => return nix::unistd::fsync(fd).map_err(io::Error::from),
    };
    match asked {
        Ok(()) => Ok(()),
        Err(Errno::ENOTTY | Errno::ENOTSUP | Errno::EINVAL) => {
            note_once(&format!(
                "this filesystem refuses {}; journal and document flushes fall back to fsync(2), which hands bytes to the device and does not persist them",
                primitive_name(guarantee)
            ));
            nix::unistd::fsync(fd).map_err(io::Error::from)
        }
        Err(e) => Err(io::Error::from(e)),
    }
}

#[cfg(not(target_os = "macos"))]
fn primitive(file: &File, guarantee: Guarantee) -> io::Result<()> {
    if guarantee == Guarantee::Ordered {
        note_once(
            "journal.sync names the ordered guarantee, which this OS has no ordering-only primitive for; fdatasync runs instead, which persists",
        );
    }
    nix::unistd::fdatasync(file.as_fd()).map_err(io::Error::from)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Mutex, PoisonError};

    static DIR_FLUSHES: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

    pub(crate) fn tally_dir(dir: &Path) {
        *DIR_FLUSHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(dir.to_path_buf())
            .or_default() += 1;
    }

    pub(crate) fn dir_flushes(dir: &Path) -> u64 {
        DIR_FLUSHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(dir)
            .copied()
            .unwrap_or(0)
    }

    #[test]
    fn the_byte_path_counts_every_flush_and_unlink_on_its_thread_and_none_off_it() {
        let t = TempDir::new("sync-path");
        let p = t.path().join("f");
        let mut f = File::create(&p).unwrap();
        f.write_all(b"bytes").unwrap();
        flush(&f, Guarantee::HandedToDevice).unwrap();
        let outer = BytePath::enter();
        flush(&f, Guarantee::HandedToDevice).unwrap();
        {
            let inner = BytePath::enter();
            flush_dir(t.path(), Guarantee::HandedToDevice).unwrap();
            unlink(&t.path().join("absent")).unwrap();
            assert_eq!(
                inner.seen(),
                BytePathTally {
                    flushes: 1,
                    unlinks: 1
                }
            );
        }
        std::thread::scope(|s| {
            s.spawn(|| flush(&f, Guarantee::HandedToDevice).unwrap());
        });
        unlink(&p).unwrap();
        assert!(!p.exists());
        assert_eq!(
            outer.seen(),
            BytePathTally {
                flushes: 2,
                unlinks: 2
            },
            "another thread's flush is off the path"
        );
        drop(outer);
        let before = TALLY.with(Cell::get);
        flush(&f, Guarantee::HandedToDevice).unwrap();
        assert_eq!(
            TALLY.with(Cell::get),
            before,
            "a flush after leaving the path is not counted"
        );
    }

    #[test]
    fn every_guarantee_flushes_a_file_and_its_directory() {
        let t = TempDir::new("sync");
        let p = t.path().join("f");
        let mut f = File::create(&p).unwrap();
        f.write_all(b"bytes").unwrap();
        for g in Guarantee::ALL {
            flush(&f, g).unwrap();
            flush_dir(t.path(), g).unwrap();
        }
    }
}
