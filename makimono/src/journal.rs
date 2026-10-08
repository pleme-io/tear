use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::sync::{self, BytePath, BytePathTally, Guarantee, JournalSync};
use crate::syncer::Syncer;
pub use crate::syncer::SyncerStats;

const SEGMENT_PREFIX: &str = "seg-";
const SEGMENT_SUFFIX: &str = ".raw";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalBounds {
    pub max_bytes: u64,
    pub segment_bytes: u64,
    pub sync: JournalSync,
}

impl Default for JournalBounds {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            segment_bytes: 4 * 1024 * 1024,
            sync: JournalSync::default(),
        }
    }
}

impl JournalBounds {
    #[must_use]
    pub fn normalized(self) -> Self {
        let segment_bytes = self.segment_bytes.max(4096);
        Self {
            max_bytes: self.max_bytes.max(segment_bytes),
            segment_bytes,
            sync: self.sync,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub at: u64,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct Segment {
    start: u64,
    len: u64,
}

impl Segment {
    fn end(self) -> u64 {
        self.start + self.len
    }
}

pub struct Journal {
    dir: PathBuf,
    bounds: JournalBounds,
    segments: VecDeque<Segment>,
    file: Option<Arc<File>>,
    lost: u64,
    syncer: Syncer,
    writer: BytePathTally,
    #[cfg(feature = "bench-probes")]
    legacy: Legacy,
}

impl Journal {
    pub fn open(dir: &Path, bounds: JournalBounds) -> io::Result<Self> {
        crate::atomic::create_private_dir(dir)?;
        let mut segments: Vec<Segment> = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(start) = name.to_str().and_then(parse_segment_name) else {
                continue;
            };
            segments.push(Segment {
                start,
                len: entry.metadata()?.len(),
            });
        }
        segments.sort_by_key(|s| s.start);
        let bounds = bounds.normalized();
        let mut journal = Self {
            dir: dir.to_path_buf(),
            bounds,
            segments: segments.into(),
            file: None,
            lost: 0,
            syncer: Syncer::new(bounds.sync, dir.to_path_buf()),
            writer: BytePathTally::default(),
            #[cfg(feature = "bench-probes")]
            legacy: Legacy::default(),
        };
        if let Some(last) = journal.segments.back().copied() {
            let file = Arc::new(open_append(&journal.segment_path(last.start))?);
            journal.syncer.current(Arc::clone(&file));
            journal.file = Some(file);
        }
        Ok(journal)
    }

    #[must_use]
    pub fn start(&self) -> u64 {
        self.segments.front().map_or(0, |s| s.start)
    }

    #[must_use]
    pub fn end(&self) -> u64 {
        self.segments.back().map_or(0, |s| s.end()) + self.lost
    }

    #[must_use]
    pub fn policy(&self) -> JournalSync {
        self.bounds.sync
    }

    #[must_use]
    pub fn flushes_before_forwarding(&self) -> bool {
        self.bounds.sync.flushes_before_forwarding() || legacy_inline()
    }

    pub fn note_lost(&mut self, bytes: u64) {
        self.lost += bytes;
    }

    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.len).sum()
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let path = BytePath::enter();
        let appended = self.append_on_path(bytes);
        let seen = path.seen();
        self.writer.flushes += seen.flushes;
        self.writer.unlinks += seen.unlinks;
        appended
    }

    fn append_on_path(&mut self, bytes: &[u8]) -> io::Result<()> {
        let rotate = self.lost > 0
            || match self.segments.back() {
                None => true,
                Some(last) => last.len >= self.bounds.segment_bytes,
            };
        if rotate {
            self.rotate()?;
        }
        let file = Arc::clone(
            self.file
                .as_ref()
                .ok_or_else(|| io::Error::other("journal has no open segment"))?,
        );
        (&*file).write_all(bytes)?;
        if let Some(last) = self.segments.back_mut() {
            last.len += bytes.len() as u64;
        }
        let n = bytes.len() as u64;
        match self.bounds.sync {
            JournalSync::WriteAhead { guarantee } => Self::inline_flush(&file, guarantee)?,
            JournalSync::GroupCommit { .. } if legacy_inline() => self.legacy_when_due(&file, n)?,
            JournalSync::GroupCommit { .. } => self.syncer.dirty(n),
            JournalSync::PageCache => {}
        }
        self.evict()
    }

    pub fn commit(&mut self) {
        self.syncer.commit();
    }

    #[must_use]
    pub fn stats(&self) -> (BytePathTally, SyncerStats) {
        (self.writer, self.syncer.stats())
    }

    pub fn read_from(&self, from: u64, max: usize) -> io::Result<Option<Chunk>> {
        let at = from.max(self.start());
        if at >= self.end() || max == 0 {
            return Ok(None);
        }
        let Some(seg) = self
            .segments
            .iter()
            .copied()
            .find(|s| at < s.end() && s.len > 0)
        else {
            return Ok(None);
        };
        let at = at.max(seg.start);
        let mut f = File::open(self.segment_path(seg.start))?;
        f.seek(SeekFrom::Start(at - seg.start))?;
        let want = usize::try_from(seg.end() - at)
            .unwrap_or(usize::MAX)
            .min(max);
        let mut data = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            let n = f.read(&mut data[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        data.truncate(filled);
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(Chunk { at, data }))
    }

    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut at = self.start();
        while let Some(chunk) = self.read_from(at, 1024 * 1024)? {
            at = chunk.at + chunk.data.len() as u64;
            out.extend_from_slice(&chunk.data);
        }
        Ok(out)
    }

    fn inline_flush(file: &File, guarantee: Guarantee) -> io::Result<()> {
        tear_types::probe!(JournalSyncs);
        sync::flush(file, guarantee)
    }

    fn inline_dir_flush(&self, guarantee: Guarantee) -> io::Result<()> {
        tear_types::probe!(JournalSyncs);
        sync::flush_dir(&self.dir, guarantee)
    }

    fn rotate(&mut self) -> io::Result<()> {
        let start = self.end();
        let file = Arc::new(open_append(&self.segment_path(start))?);
        let closed = self.file.replace(Arc::clone(&file));
        self.segments.push_back(Segment { start, len: 0 });
        self.lost = 0;
        match self.bounds.sync {
            JournalSync::WriteAhead { guarantee } => {
                self.syncer.current(file);
                self.inline_dir_flush(guarantee)
            }
            JournalSync::GroupCommit { guarantee, .. } if legacy_inline() => {
                self.syncer.current(file);
                match closed {
                    Some(c) => Self::inline_flush(&c, guarantee),
                    None => Ok(()),
                }
            }
            JournalSync::GroupCommit { .. } | JournalSync::PageCache => {
                self.syncer.rotated(closed, file);
                Ok(())
            }
        }
    }

    fn evict(&mut self) -> io::Result<()> {
        while self.segments.len() > 1 && self.retained_bytes() > self.bounds.max_bytes {
            let Some(oldest) = self.segments.pop_front() else {
                break;
            };
            let path = self.segment_path(oldest.start);
            if legacy_inline() {
                sync::unlink(&path)?;
            } else {
                self.syncer.unlink(path);
            }
        }
        Ok(())
    }

    fn segment_path(&self, start: u64) -> PathBuf {
        self.dir
            .join(format!("{SEGMENT_PREFIX}{start:020}{SEGMENT_SUFFIX}"))
    }
}

#[cfg(feature = "bench-probes")]
struct Legacy {
    unsynced: u64,
    last: std::time::Instant,
}

#[cfg(feature = "bench-probes")]
impl Default for Legacy {
    fn default() -> Self {
        Self {
            unsynced: 0,
            last: std::time::Instant::now(),
        }
    }
}

#[cfg(feature = "bench-probes")]
fn legacy_inline() -> bool {
    tear_types::probes::active(tear_types::probes::Fault::InlineFlush)
}

#[cfg(not(feature = "bench-probes"))]
const fn legacy_inline() -> bool {
    false
}

impl Journal {
    #[cfg(feature = "bench-probes")]
    fn legacy_when_due(&mut self, file: &File, n: u64) -> io::Result<()> {
        let JournalSync::GroupCommit {
            guarantee,
            interval_ms,
            max_unsynced_bytes,
        } = self.bounds.sync
        else {
            return Ok(());
        };
        self.legacy.unsynced += n;
        let due = self.legacy.unsynced >= max_unsynced_bytes.get()
            || self.legacy.last.elapsed() >= std::time::Duration::from_millis(interval_ms.get());
        if due {
            Self::inline_flush(file, guarantee)?;
            self.legacy = Legacy::default();
        }
        Ok(())
    }

    #[cfg(not(feature = "bench-probes"))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    const fn legacy_when_due(&self, _: &File, _: u64) -> io::Result<()> {
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

fn parse_segment_name(name: &str) -> Option<u64> {
    name.strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::num::NonZeroU64;
    use std::time::{Duration, Instant};

    fn nz(n: u64) -> NonZeroU64 {
        NonZeroU64::new(n).unwrap()
    }

    fn small(sync: JournalSync) -> JournalBounds {
        JournalBounds {
            max_bytes: 3 * 4096,
            segment_bytes: 4096,
            sync,
        }
    }

    fn group(interval_ms: u64, max: u64) -> JournalSync {
        JournalSync::GroupCommit {
            guarantee: Guarantee::Persisted,
            interval_ms: nz(interval_ms),
            max_unsynced_bytes: nz(max),
        }
    }

    fn eventually(holds: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if holds() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn append_then_reopen_reads_back_every_byte_in_order() {
        let t = TempDir::new("journal-reopen");
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        {
            let mut j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
            for chunk in payload.chunks(777) {
                j.append(chunk).unwrap();
            }
            assert_eq!(j.end(), payload.len() as u64);
        }
        let j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
        assert_eq!(j.start(), 0);
        assert_eq!(j.end(), payload.len() as u64);
        assert_eq!(j.read_all().unwrap(), payload);
    }

    #[test]
    fn eviction_keeps_the_bound_and_offsets_stay_absolute() {
        let t = TempDir::new("journal-evict");
        let mut j = Journal::open(t.path(), small(group(3_600_000, 1 << 30))).unwrap();
        let mut written = 0u64;
        for i in 0..40u32 {
            let block = vec![u8::try_from(i % 256).unwrap(); 1000];
            j.append(&block).unwrap();
            written += 1000;
        }
        assert_eq!(j.end(), written);
        assert!(j.retained_bytes() <= small(JournalSync::PageCache).max_bytes + 4096);
        assert!(j.start() > 0, "oldest segments must have been evicted");
        let tail = j.read_all().unwrap();
        assert_eq!(tail.len() as u64, j.end() - j.start());
        let first = j.read_from(0, 10).unwrap().unwrap();
        assert_eq!(
            first.at,
            j.start(),
            "a read below the horizon starts at the oldest byte"
        );
    }

    #[test]
    fn appending_after_reopen_continues_the_same_offset_space() {
        let t = TempDir::new("journal-continue");
        {
            let mut j = Journal::open(t.path(), small(JournalSync::default())).unwrap();
            j.append(b"hello ").unwrap();
        }
        let mut j = Journal::open(t.path(), small(JournalSync::default())).unwrap();
        j.append(b"world").unwrap();
        assert_eq!(j.read_all().unwrap(), b"hello world");
        let mid = j.read_from(6, 100).unwrap().unwrap();
        assert_eq!(
            mid,
            Chunk {
                at: 6,
                data: b"world".to_vec()
            }
        );
        assert!(j.read_from(11, 100).unwrap().is_none());
    }

    #[test]
    fn a_lost_write_leaves_a_gap_that_reads_skip_and_offsets_never_reuse() {
        let t = TempDir::new("journal-gap");
        let mut j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
        j.append(b"abc").unwrap();
        j.note_lost(5);
        assert_eq!(j.end(), 8);
        j.append(b"xyz").unwrap();
        assert_eq!(j.end(), 11);
        assert_eq!(j.read_all().unwrap(), b"abcxyz");
        let after_gap = j.read_from(4, 100).unwrap().unwrap();
        assert_eq!(
            after_gap,
            Chunk {
                at: 8,
                data: b"xyz".to_vec()
            }
        );
        drop(j);
        let j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
        assert_eq!(j.end(), 11);
    }

    #[test]
    fn unrelated_files_in_the_directory_are_ignored() {
        let t = TempDir::new("journal-ignore");
        fs::write(t.path().join("meta.json"), b"{}").unwrap();
        fs::write(t.path().join("seg-notanumber.raw"), b"zzz").unwrap();
        let mut j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
        j.append(b"ok").unwrap();
        assert_eq!(j.read_all().unwrap(), b"ok");
    }

    #[test]
    fn group_commit_never_flushes_or_unlinks_on_the_writer() {
        let t = TempDir::new("journal-beside");
        let mut j = Journal::open(t.path(), small(group(20, 1 << 30))).unwrap();
        for i in 0..40u32 {
            j.append(&[u8::try_from(i % 256).unwrap(); 1000]).unwrap();
        }
        assert!(j.start() > 0, "the flood rotated and evicted");
        j.commit();
        let (writer, syncer) = j.stats();
        assert_eq!(
            writer,
            BytePathTally::default(),
            "nothing ran on the writer"
        );
        assert!(syncer.flushes > 0, "the syncer flushed: {syncer:?}");
        assert!(syncer.unlinks > 0, "the syncer unlinked: {syncer:?}");
        let segments = fs::read_dir(t.path()).unwrap().count() as u64;
        assert!(
            segments <= 4,
            "evicted segments are gone after a commit: {segments}"
        );
    }

    #[test]
    fn group_commit_flushes_within_its_interval_and_then_parks() {
        let t = TempDir::new("journal-interval");
        let mut j = Journal::open(t.path(), small(group(30, 1 << 30))).unwrap();
        j.append(b"one key").unwrap();
        assert!(
            eventually(|| j.stats().1.flushes >= 2),
            "the new segment's directory and the key are flushed within the interval"
        );
        let settled = j.stats().1.flushes;
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            j.stats().1.flushes,
            settled,
            "a clean journal is never flushed again"
        );
    }

    #[test]
    fn group_commit_flushes_early_once_the_bound_is_unsynced() {
        let t = TempDir::new("journal-bound");
        let mut j = Journal::open(t.path(), small(group(3_600_000, 4_096))).unwrap();
        j.append(&[7u8; 2_000]).unwrap();
        assert!(
            eventually(|| j.stats().1.flushes >= 1),
            "the new segment's directory"
        );
        let directory = j.stats().1.flushes;
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            j.stats().1.flushes,
            directory,
            "under the bound and inside the interval"
        );
        j.append(&[7u8; 2_500]).unwrap();
        assert!(
            eventually(|| j.stats().1.flushes > directory),
            "the bound was crossed"
        );
    }

    #[test]
    fn a_syncer_that_cannot_start_flushes_on_the_writer_only_when_due() {
        let t = TempDir::new("journal-refused");
        let mut j = Journal::open(t.path(), small(group(3_600_000, 4_096))).unwrap();
        j.syncer.refuse_thread();
        for _ in 0..3 {
            j.append(&[1u8; 1_000]).unwrap();
        }
        assert_eq!(
            j.stats().0.flushes,
            1,
            "the first segment's directory is due at once; the bytes are not"
        );
        j.append(&[1u8; 1_500]).unwrap();
        assert_eq!(j.stats().0.flushes, 2, "the bound came due");
        assert_eq!(j.stats().1.flushes, 2);
    }

    #[test]
    fn write_ahead_flushes_every_append_before_it_returns() {
        let t = TempDir::new("journal-ahead");
        let mut j = Journal::open(
            t.path(),
            small(JournalSync::WriteAhead {
                guarantee: Guarantee::HandedToDevice,
            }),
        )
        .unwrap();
        for _ in 0..5 {
            j.append(b"key").unwrap();
        }
        let (writer, syncer) = j.stats();
        assert_eq!(
            writer.flushes, 6,
            "five appends and the first segment's directory"
        );
        assert_eq!(syncer.flushes, 0);
    }

    #[test]
    fn page_cache_never_flushes_but_still_evicts_beside() {
        let t = TempDir::new("journal-pagecache");
        let mut j = Journal::open(t.path(), small(JournalSync::PageCache)).unwrap();
        for i in 0..40u32 {
            j.append(&[u8::try_from(i % 256).unwrap(); 1000]).unwrap();
        }
        j.commit();
        let (writer, syncer) = j.stats();
        assert_eq!(writer, BytePathTally::default());
        assert_eq!(syncer.flushes, 0);
        assert!(syncer.unlinks > 0);
    }

    #[test]
    fn a_commit_lands_every_byte_appended_before_it() {
        let t = TempDir::new("journal-commit");
        let mut j = Journal::open(t.path(), small(group(3_600_000, 1 << 30))).unwrap();
        j.append(b"durable").unwrap();
        j.commit();
        let after_first = j.stats().1.flushes;
        assert!(after_first >= 1);
        j.append(b" and more").unwrap();
        j.commit();
        assert!(j.stats().1.flushes > after_first);
    }
}
