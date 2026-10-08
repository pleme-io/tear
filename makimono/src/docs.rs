use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::atomic::{self, Publish};
use crate::worker::Worker;

pub const DEBOUNCE: Duration = Duration::from_millis(50);

type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct DocWriter {
    shared: Arc<Shared>,
    debounce: Duration,
    thread: Mutex<Worker>,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    written: Condvar,
}

#[derive(Default)]
struct Queue {
    pending: BTreeMap<PathBuf, (Vec<u8>, Publish)>,
    since: Option<Instant>,
    queued: u64,
    written: u64,
    urgent: bool,
    closing: bool,
    gate: Option<Gate>,
    refused: u64,
    failed: u64,
    failed_taken: u64,
}

fn lock(m: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DocWriter {
    #[must_use]
    pub fn new(debounce: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                wake: Condvar::new(),
                written: Condvar::new(),
            }),
            debounce,
            thread: Mutex::new(Worker::default()),
        }
    }

    pub fn gate(&self, gate: impl Fn() -> bool + Send + Sync + 'static) {
        lock(&self.shared.queue).gate = Some(Arc::new(gate));
    }

    pub fn put_json<T: Serialize>(
        &self,
        path: PathBuf,
        value: &T,
        publish: Publish,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.put(path, bytes, publish);
        Ok(())
    }

    pub fn put(&self, path: PathBuf, bytes: Vec<u8>, publish: Publish) {
        {
            let mut q = lock(&self.shared.queue);
            q.pending.insert(path, (bytes, publish));
            q.queued += 1;
            if q.since.is_none() {
                q.since = Some(Instant::now());
            }
        }
        if self.ensure_thread() {
            self.shared.wake.notify_one();
        } else {
            self.settle_inline();
        }
    }

    #[must_use]
    pub fn pending(&self, path: &Path) -> Option<Vec<u8>> {
        lock(&self.shared.queue)
            .pending
            .get(path)
            .map(|(b, _)| b.clone())
    }

    pub fn settle(&self) {
        let mut q = lock(&self.shared.queue);
        let target = q.queued;
        if q.written >= target {
            return;
        }
        if !self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .started()
        {
            drop(q);
            self.settle_inline();
            return;
        }
        q.urgent = true;
        self.shared.wake.notify_one();
        while q.written < target {
            q = self
                .shared
                .written
                .wait(q)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[must_use]
    pub fn refused(&self) -> u64 {
        lock(&self.shared.queue).refused
    }

    pub fn take_failures(&self) -> u64 {
        let mut q = lock(&self.shared.queue);
        let since = q.failed - q.failed_taken;
        q.failed_taken = q.failed;
        since
    }

    fn settle_inline(&self) {
        let (batch, target, gate) = take(&mut lock(&self.shared.queue));
        write_batch(&self.shared, &batch, target, gate.as_ref());
    }

    fn ensure_thread(&self) -> bool {
        let debounce = self.debounce;
        self.thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running(
                "makimono-docs",
                "documents are written on the caller's thread",
                || {
                    let shared = Arc::clone(&self.shared);
                    move || run(&shared, debounce)
                },
            )
    }
}

type Batch = BTreeMap<PathBuf, (Vec<u8>, Publish)>;

fn take(q: &mut Queue) -> (Batch, u64, Option<Gate>) {
    q.since = None;
    q.urgent = false;
    (std::mem::take(&mut q.pending), q.queued, q.gate.clone())
}

fn write_batch(shared: &Shared, batch: &Batch, target: u64, gate: Option<&Gate>) {
    let open = gate.is_none_or(|g| g());
    let mut failed = 0;
    if open {
        for (path, (bytes, publish)) in batch {
            if let Err(e) = atomic::write_existing_dir(path, bytes, *publish) {
                failed += 1;
                tracing::warn!(path = %path.display(), error = %e, "makimono: a deferred document write failed");
            }
        }
    } else {
        tracing::warn!(
            documents = batch.len(),
            "makimono: deferred document writes dropped: this process no longer holds the session store"
        );
    }
    let mut q = lock(&shared.queue);
    q.written = q.written.max(target);
    q.failed += failed;
    if !open {
        q.refused += batch.len() as u64;
    }
    shared.written.notify_all();
}

fn run(shared: &Shared, debounce: Duration) {
    let mut q = lock(&shared.queue);
    loop {
        if q.pending.is_empty() {
            if q.closing {
                return;
            }
            q = shared.wake.wait(q).unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        if !q.urgent && !q.closing {
            let due = q.since.unwrap_or_else(Instant::now) + debounce;
            let now = Instant::now();
            if now < due {
                q = shared
                    .wake
                    .wait_timeout(q, due - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                continue;
            }
        }
        let (batch, target, gate) = take(&mut q);
        drop(q);
        write_batch(shared, &batch, target, gate.as_ref());
        q = lock(&shared.queue);
    }
}

impl Drop for DocWriter {
    fn drop(&mut self) {
        lock(&self.shared.queue).closing = true;
        self.shared.wake.notify_one();
        let joined = self
            .thread
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .join();
        if !joined {
            self.settle_inline();
        }
    }
}

impl fmt::Debug for DocWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let q = lock(&self.shared.queue);
        f.debug_struct("DocWriter")
            .field("debounce", &self.debounce)
            .field("pending", &q.pending.len())
            .field("queued", &q.queued)
            .field("written", &q.written)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[test]
    fn a_put_lands_after_the_debounce_and_settle_waits_for_it() {
        let t = TempDir::new("docs-settle");
        let w = DocWriter::new(Duration::from_secs(3_600));
        let p = t.path().join("doc.json");
        w.put(p.clone(), b"one".to_vec(), Publish::Rename);
        assert!(!p.exists(), "the write is deferred, not done on the caller");
        assert_eq!(w.pending(&p).as_deref(), Some(&b"one"[..]));
        w.settle();
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        assert!(w.pending(&p).is_none());
    }

    #[test]
    fn writes_to_one_path_coalesce_to_the_last() {
        let t = TempDir::new("docs-coalesce");
        let w = DocWriter::new(Duration::from_secs(3_600));
        let p = t.path().join("doc.json");
        for i in 0..50u8 {
            w.put(p.clone(), vec![i], Publish::RenameAndFlushDir);
        }
        w.settle();
        assert_eq!(std::fs::read(&p).unwrap(), vec![49]);
        assert!(atomic::temps_of(&p).is_empty());
    }

    #[test]
    fn the_writer_lands_on_its_own_within_the_debounce() {
        let t = TempDir::new("docs-debounce");
        let w = DocWriter::new(Duration::from_millis(20));
        let p = t.path().join("doc.json");
        w.put(p.clone(), b"x".to_vec(), Publish::Rename);
        let until = Instant::now() + Duration::from_secs(10);
        while !p.exists() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
    }

    #[test]
    fn dropping_the_writer_lands_what_is_pending() {
        let t = TempDir::new("docs-drop");
        let p = t.path().join("doc.json");
        {
            let w = DocWriter::new(Duration::from_secs(3_600));
            w.put(p.clone(), b"kept".to_vec(), Publish::Rename);
        }
        assert_eq!(std::fs::read(&p).unwrap(), b"kept");
    }

    #[test]
    fn a_deferred_write_never_recreates_a_directory_moved_away() {
        let t = TempDir::new("docs-moved");
        let w = DocWriter::new(Duration::from_secs(3_600));
        let dir = t.path().join("sessions").join("s");
        std::fs::create_dir_all(&dir).unwrap();
        w.put(
            dir.join("session.json"),
            b"{}".to_vec(),
            Publish::RenameAndFlushDir,
        );
        std::fs::rename(&dir, t.path().join("archived")).unwrap();
        w.settle();
        assert!(!dir.exists(), "an archived session must stay archived");
    }

    #[test]
    fn a_failed_write_is_counted_once_for_the_owner_to_retry() {
        let t = TempDir::new("docs-failed");
        let w = DocWriter::new(Duration::from_secs(3_600));
        w.put(
            t.path().join("absent").join("doc.json"),
            b"x".to_vec(),
            Publish::Rename,
        );
        w.put(t.path().join("doc.json"), b"y".to_vec(), Publish::Rename);
        w.settle();
        assert_eq!(w.take_failures(), 1);
        assert_eq!(w.take_failures(), 0, "a failure is handed over once");
        assert_eq!(std::fs::read(t.path().join("doc.json")).unwrap(), b"y");
    }

    #[test]
    fn a_closed_gate_drops_the_batch_and_counts_it() {
        let t = TempDir::new("docs-gate");
        let w = DocWriter::new(Duration::from_secs(3_600));
        let open = Arc::new(AtomicBool::new(false));
        let o = Arc::clone(&open);
        w.gate(move || o.load(Ordering::SeqCst));
        let p = t.path().join("doc.json");
        w.put(p.clone(), b"lost".to_vec(), Publish::Rename);
        w.settle();
        assert!(!p.exists(), "a writer that lost the store writes nothing");
        assert_eq!(w.refused(), 1);
        open.store(true, Ordering::SeqCst);
        w.put(p.clone(), b"won".to_vec(), Publish::Rename);
        w.settle();
        assert_eq!(std::fs::read(&p).unwrap(), b"won");
    }
}
