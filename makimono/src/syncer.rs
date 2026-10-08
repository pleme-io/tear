use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::sync::{self, Guarantee, JournalSync};
use crate::worker::Worker;

#[derive(Default)]
struct Work {
    current: Option<Arc<File>>,
    dirty: u64,
    dirty_since: Option<Instant>,
    closed: Vec<Arc<File>>,
    flush_dir: bool,
    unlink: Vec<PathBuf>,
    requested: u64,
    completed: u64,
    closing: bool,
    failures: u64,
    flushes: u64,
    unlinks: u64,
}

struct Shared {
    work: Mutex<Work>,
    wake: Condvar,
    done: Condvar,
}

fn lock(m: &Mutex<Work>) -> MutexGuard<'_, Work> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Syncer {
    shared: Arc<Shared>,
    policy: JournalSync,
    dir: PathBuf,
    worker: Worker,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncerStats {
    pub flushes: u64,
    pub unlinks: u64,
    pub failures: u64,
}

impl Syncer {
    pub(crate) fn new(policy: JournalSync, dir: PathBuf) -> Self {
        Self {
            shared: Arc::new(Shared {
                work: Mutex::new(Work::default()),
                wake: Condvar::new(),
                done: Condvar::new(),
            }),
            policy,
            dir,
            worker: Worker::default(),
        }
    }

    fn running(&mut self) -> bool {
        let shared = &self.shared;
        let policy = self.policy;
        let dir = &self.dir;
        self.worker.running(
            "makimono-syncer",
            "the journal's flushes run on its writer when due, where they ran before R17",
            || {
                let shared = Arc::clone(shared);
                let dir = dir.clone();
                move || run(&shared, policy, &dir)
            },
        )
    }

    pub(crate) fn current(&mut self, file: Arc<File>) {
        lock(&self.shared.work).current = Some(file);
    }

    pub(crate) fn dirty(&mut self, n: u64) {
        let JournalSync::GroupCommit {
            max_unsynced_bytes, ..
        } = self.policy
        else {
            return;
        };
        let wake = {
            let mut w = lock(&self.shared.work);
            let before = w.dirty;
            w.dirty += n;
            if before == 0 {
                w.dirty_since = Some(Instant::now());
            }
            before == 0
                || (before < max_unsynced_bytes.get() && w.dirty >= max_unsynced_bytes.get())
        };
        if wake || self.worker.refused() {
            self.notify();
        }
    }

    pub(crate) fn rotated(&mut self, closed: Option<Arc<File>>, current: Arc<File>) {
        let hand_off = matches!(self.policy, JournalSync::GroupCommit { .. });
        {
            let mut w = lock(&self.shared.work);
            if hand_off {
                w.closed.extend(closed);
                w.flush_dir = true;
            }
            w.current = Some(current);
        }
        if hand_off {
            self.notify();
        }
    }

    pub(crate) fn unlink(&mut self, path: PathBuf) {
        lock(&self.shared.work).unlink.push(path);
        self.notify();
    }

    pub(crate) fn commit(&mut self) {
        let target = {
            let mut w = lock(&self.shared.work);
            w.requested += 1;
            w.requested
        };
        if !self.running() {
            self.drain_inline();
            return;
        }
        self.shared.wake.notify_one();
        let mut w = lock(&self.shared.work);
        while w.completed < target {
            w = self
                .shared
                .done
                .wait(w)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(crate) fn stats(&self) -> SyncerStats {
        let w = lock(&self.shared.work);
        SyncerStats {
            flushes: w.flushes,
            unlinks: w.unlinks,
            failures: w.failures,
        }
    }

    fn notify(&mut self) {
        if self.running() {
            self.shared.wake.notify_one();
            return;
        }
        let due = due(&lock(&self.shared.work), self.policy).is_ok();
        if due {
            self.drain(false);
        }
    }

    fn drain_inline(&self) {
        self.drain(true);
    }

    fn drain(&self, force: bool) {
        let batch = take(&mut lock(&self.shared.work), self.policy, force);
        execute(&self.shared, &batch, self.policy, &self.dir);
    }

    #[cfg(test)]
    pub(crate) fn refuse_thread(&mut self) {
        self.worker.refuse();
    }
}

impl Drop for Syncer {
    fn drop(&mut self) {
        lock(&self.shared.work).closing = true;
        self.shared.wake.notify_one();
        if !self.worker.join() {
            self.drain(false);
        }
    }
}

struct Batch {
    files: Vec<Arc<File>>,
    flush_dir: bool,
    unlink: Vec<PathBuf>,
    target: u64,
}

fn take(w: &mut Work, policy: JournalSync, force: bool) -> Batch {
    let mut files = std::mem::take(&mut w.closed);
    let flushing = matches!(policy, JournalSync::GroupCommit { .. });
    if flushing && (w.dirty > 0 || force) {
        files.extend(w.current.clone());
    }
    w.dirty = 0;
    w.dirty_since = None;
    Batch {
        files,
        flush_dir: std::mem::take(&mut w.flush_dir),
        unlink: std::mem::take(&mut w.unlink),
        target: w.requested,
    }
}

fn execute(shared: &Shared, batch: &Batch, policy: JournalSync, dir: &std::path::Path) {
    let guarantee = policy.guarantee().unwrap_or(Guarantee::Persisted);
    let mut failures = 0;
    let mut flushes = 0;
    for f in &batch.files {
        flushes += 1;
        tear_types::probe!(JournalSyncs);
        if let Err(e) = sync::flush(f, guarantee) {
            failures += 1;
            report(&e, "a journal flush");
        }
    }
    if batch.flush_dir {
        flushes += 1;
        tear_types::probe!(JournalSyncs);
        if let Err(e) = sync::flush_dir(dir, guarantee) {
            failures += 1;
            report(&e, "a journal directory flush");
        }
    }
    let mut unlinks = 0;
    for p in &batch.unlink {
        unlinks += 1;
        tear_types::probe!(JournalUnlinks);
        if let Err(e) = sync::unlink(p) {
            failures += 1;
            report(&e, "an evicted segment's unlink");
        }
    }
    let mut w = lock(&shared.work);
    w.completed = w.completed.max(batch.target);
    w.failures += failures;
    w.flushes += flushes;
    w.unlinks += unlinks;
    shared.done.notify_all();
}

fn report(e: &io::Error, what: &str) {
    eprintln!(
        "makimono: {what} failed ({e}); the bytes stay in the page cache and the next flush retries them"
    );
}

fn due(w: &Work, policy: JournalSync) -> Result<(), Option<Duration>> {
    if !w.closed.is_empty() || w.flush_dir || !w.unlink.is_empty() || w.requested > w.completed {
        return Ok(());
    }
    let JournalSync::GroupCommit {
        interval_ms,
        max_unsynced_bytes,
        ..
    } = policy
    else {
        return Err(None);
    };
    let Some(since) = w.dirty_since.filter(|_| w.dirty > 0) else {
        return Err(None);
    };
    if w.dirty >= max_unsynced_bytes.get() {
        return Ok(());
    }
    let at = since + Duration::from_millis(interval_ms.get());
    let now = Instant::now();
    if now >= at {
        Ok(())
    } else {
        Err(Some(at - now))
    }
}

fn run(shared: &Shared, policy: JournalSync, dir: &std::path::Path) {
    let mut w = lock(&shared.work);
    loop {
        match due(&w, policy) {
            Ok(()) => {}
            Err(_) if w.closing => {
                let batch = take(&mut w, policy, false);
                drop(w);
                execute(shared, &batch, policy, dir);
                return;
            }
            Err(None) => {
                w = shared.wake.wait(w).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            Err(Some(left)) => {
                w = shared
                    .wake
                    .wait_timeout(w, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                continue;
            }
        }
        let force = w.requested > w.completed;
        let batch = take(&mut w, policy, force);
        drop(w);
        execute(shared, &batch, policy, dir);
        w = lock(&shared.work);
    }
}
