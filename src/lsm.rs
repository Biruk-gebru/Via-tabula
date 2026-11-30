// Trick question: what's the locking mechanism for the MemTable write and read?
// Answer: both use RwLock. Multiple readers can hold the read lock at the same time
// (unlike Mutex, which serializes even reader-vs-reader), which means better DB access
// time under read-heavy load. Same for the LevelManager.
//
// So on compaction, the ideal picture is: read from the files while the merge is
// happening, and only delete them after readers are done. In practice that's close to
// what happens on disk already: draining the tracked paths out of LevelManager is
// instant, in-memory bookkeeping, but the actual files aren't deleted until after
// merge_sstables has already finished successfully, so they stay readable throughout
// the merge. What actually governs concurrent access is the RwLock on LevelManager, not
// file deletion timing. Rust's RwLock doesn't let us choose to interrupt an active
// reader though; there's no preemption in the safe API at all. If compaction needs the
// write lock while a reader already holds the read lock, the write-lock acquisition
// simply blocks until that reader releases it. The real choice available is whether to
// block and wait (write()) or use try_write() to skip this round and retry later
// without stalling the compaction thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::levels::LevelManager;
use crate::memtable::MemTable;
use crate::sstable::reader::{ReadTrace, SsTableReader};
use crate::sstable::writer::SsTableError;
use crate::types::is_tombstone;
use crate::wal::{Wal, WalEntry, WalError};

const DEFAULT_FLUSH_THRESHOLD: usize = 4 * 1024 * 1024;

pub const WAL_FILE_NAME: &str = "wal.log";

// One stop a traced get made, newest data first. The last step is where the answer came
// from, unless the key was found nowhere.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceStep {
    MemTable { found: Found },
    // the MemTable that is mid-flush, still readable until its file reaches L0
    Flushing { found: Found },
    File { level: usize, path: PathBuf, read: ReadTrace, found: Found },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Found {
    Value,
    Tombstone,
    Missing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileStats {
    pub path: PathBuf,
    pub bytes: u64,
    // None only for an SSTable with no records
    pub key_range: Option<(Vec<u8>, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LsmStats {
    pub memtable_bytes: usize,
    pub memtable_entries: usize,
    pub flush_threshold: usize,
    pub wal_bytes: u64,
    // levels[0] is L0 oldest to newest, as LevelManager stores it
    pub levels: Vec<Vec<FileStats>>,
}

fn found(value: &[u8]) -> Found {
    if is_tombstone(value) { Found::Tombstone } else { Found::Value }
}

#[derive(Debug)]
pub enum LsmError {
    Io,
}

impl From<WalError> for LsmError {
    fn from(_: WalError) -> Self {
        LsmError::Io
    }
}

impl From<SsTableError> for LsmError {
    fn from(_: SsTableError) -> Self {
        LsmError::Io
    }
}

pub struct Lsm {
    dir: PathBuf,
    mem: RwLock<MemTable>,
    // The MemTable currently being written to disk. Without it, a flushed MemTable's
    // data is in neither the MemTable nor L0 between the swap and the file landing,
    // and reads in that window see written keys as missing.
    flushing: RwLock<Option<Arc<MemTable>>>,
    wal: Mutex<Wal>,
    // Arc, not a bare RwLock: the background compaction thread needs to keep touching
    // this after open() returns and the caller moves/owns the returned Lsm, so this
    // lock has to be independently, jointly owned rather than borrowed from self.
    levels: Arc<RwLock<LevelManager>>,
    flush_threshold: usize,
    shutdown: Arc<AtomicBool>,
    compaction_thread: Option<JoinHandle<()>>,
}

const COMPACTION_POLL_INTERVAL: Duration = Duration::from_millis(200);

impl Drop for Lsm {
    // Signals the background thread to stop, then blocks until it actually has -
    // "shuts down cleanly" means this returns only once the thread has genuinely
    // exited, not just that we asked it to.
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.compaction_thread.take() {
            let _ = handle.join();
        }
    }
}

// Rebuilds LevelManager on startup from whatever SSTable files already exist in dir,
// so files flushed/compacted in a previous session aren't left orphaned and invisible.
// Level is read from each file's own name (l0_..., l1_..., matching next_sstable_path
// and LevelManager::compact's naming), no separate manifest file needed. Files within
// each level are sorted by name, which sorts chronologically here since the suffix is
// a nanosecond timestamp, so get's newest-to-oldest L0 scan still means something.
fn discover_levels(dir: &Path) -> Result<LevelManager, LsmError> {
    let mut manager = LevelManager::new();
    manager.levels.push(Vec::new()); // L0
    manager.levels.push(Vec::new()); // L1

    for entry in std::fs::read_dir(dir).map_err(|_| LsmError::Io)? {
        let path = entry.map_err(|_| LsmError::Io)?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".sst") {
            continue;
        }

        let Some(level_str) = name.strip_prefix('l').and_then(|rest| rest.split('_').next())
        else {
            continue;
        };
        let Ok(level) = level_str.parse::<usize>() else {
            continue;
        };

        while manager.levels.len() <= level {
            manager.levels.push(Vec::new());
        }
        manager.levels[level].push(path);
    }

    for level in manager.levels.iter_mut() {
        level.sort();
    }

    Ok(manager)
}

impl Lsm {
    pub fn open(dir: &Path) -> Result<Self, LsmError> {
        std::fs::create_dir_all(dir).map_err(|_| LsmError::Io)?;

        let wal_path = dir.join(WAL_FILE_NAME);
        let wal = Wal::open(&wal_path)?;

        // rebuild the MemTable from whatever the WAL already holds, in case the
        // process was restarted after writes were appended but before they were
        // flushed to an SSTable
        let mut mem = MemTable::new();
        for entry in Wal::replay(&wal_path)? {
            match entry {
                WalEntry::Put { key, value } => mem.set(key, value),
                WalEntry::Delete { key } => mem.delete(key),
            }
        }

        let levels = Arc::new(RwLock::new(discover_levels(dir)?));
        let shutdown = Arc::new(AtomicBool::new(false));

        let compaction_thread = {
            let levels = Arc::clone(&levels);
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                while !shutdown.load(Ordering::Relaxed) {
                    thread::sleep(COMPACTION_POLL_INTERVAL);

                    let needs_compaction = levels.read().unwrap().needs_compaction();
                    if needs_compaction {
                        if let Err(err) = levels.write().unwrap().compact() {
                            eprintln!("background compaction failed: {err:?}");
                        }
                    }
                }
            })
        };

        Ok(Lsm {
            dir: dir.to_path_buf(),
            mem: RwLock::new(mem),
            flushing: RwLock::new(None),
            wal: Mutex::new(wal),
            levels,
            flush_threshold: DEFAULT_FLUSH_THRESHOLD,
            shutdown,
            compaction_thread: Some(compaction_thread),
        })
    }

    pub fn set(&self, key: Vec<u8>, value: Vec<u8>) -> Result<(), LsmError> {
        {
            let mut wal = self.wal.lock().unwrap();
            // sync=false: preserves Lsm's existing default (throughput over the
            // per-write durability sync=true would add). See Wal::append's comment.
            wal.append(
                &WalEntry::Put {
                    key: key.clone(),
                    value: value.clone(),
                },
                false,
            )?;
        }

        let needs_flush = {
            let mut mem = self.mem.write().unwrap();
            mem.set(key, value);
            mem.size_bytes() >= self.flush_threshold
        };

        if needs_flush {
            self.flush_memtable()?;
        }

        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, LsmError> {
        self.lookup(key, None)
    }

    // get, plus every stop the lookup made on the way to its answer.
    pub fn get_traced(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, Vec<TraceStep>), LsmError> {
        let mut trace = Vec::new();
        let value = self.lookup(key, Some(&mut trace))?;
        Ok((value, trace))
    }

    fn lookup(
        &self,
        key: &[u8],
        mut trace: Option<&mut Vec<TraceStep>>,
    ) -> Result<Option<Vec<u8>>, LsmError> {
        // MemTable first: it's the only place still-unflushed, most current writes live
        {
            let mem = self.mem.read().unwrap();
            let hit = mem.get(key);
            if let Some(trace) = trace.as_mut() {
                let found = hit.map(|v| found(v)).unwrap_or(Found::Missing);
                trace.push(TraceStep::MemTable { found });
            }
            if let Some(value) = hit {
                return Ok(if is_tombstone(value) {
                    None
                } else {
                    Some(value.clone())
                });
            }
        }

        let flushing = self.flushing.read().unwrap().clone();
        if let Some(flushing) = flushing {
            let hit = flushing.get(key);
            if let Some(trace) = trace.as_mut() {
                let found = hit.map(|v| found(v)).unwrap_or(Found::Missing);
                trace.push(TraceStep::Flushing { found });
            }
            if let Some(value) = hit {
                return Ok(if is_tombstone(value) { None } else { Some(value.clone()) });
            }
        }

        let levels = self.levels.read().unwrap();

        // L0: files were pushed in append order (oldest at index 0), so newest-to-oldest
        // means walking the list in reverse. L1+: each level's files have non-overlapping
        // ranges, so at most one file per level can actually hold the key; get_raw's
        // Bloom filter check makes checking every file in a level cheap for the ones
        // that don't.
        let newest_first = levels.levels.iter().enumerate().flat_map(|(level, files)| {
            let files: Box<dyn Iterator<Item = &PathBuf>> = if level == 0 {
                Box::new(files.iter().rev())
            } else {
                Box::new(files.iter())
            };
            files.map(move |path| (level, path))
        });

        for (level, path) in newest_first {
            let mut reader = SsTableReader::open(path)?;
            let (value, read) = reader.get_raw_traced(key)?;
            if let Some(trace) = trace.as_mut() {
                let found = value.as_deref().map(found).unwrap_or(Found::Missing);
                trace.push(TraceStep::File { level, path: path.clone(), read, found });
            }
            if let Some(value) = value {
                return Ok(if is_tombstone(&value) { None } else { Some(value) });
            }
        }

        Ok(None)
    }

    // A point-in-time picture of the engine for display. Each file is opened to read
    // its key range while the levels read lock is held, so compaction can't delete a
    // file out from under it.
    pub fn stats(&self) -> Result<LsmStats, LsmError> {
        let (memtable_bytes, memtable_entries) = {
            let mem = self.mem.read().unwrap();
            (mem.size_bytes(), mem.len())
        };
        let wal_bytes = std::fs::metadata(self.dir.join(WAL_FILE_NAME))
            .map(|m| m.len())
            .unwrap_or(0);

        let levels = self.levels.read().unwrap();
        let mut level_stats = Vec::with_capacity(levels.levels.len());
        for files in &levels.levels {
            let mut file_stats = Vec::with_capacity(files.len());
            for path in files {
                let bytes = std::fs::metadata(path).map_err(|_| LsmError::Io)?.len();
                let key_range = SsTableReader::open(path)?.key_range()?;
                file_stats.push(FileStats { path: path.clone(), bytes, key_range });
            }
            level_stats.push(file_stats);
        }

        Ok(LsmStats {
            memtable_bytes,
            memtable_entries,
            flush_threshold: self.flush_threshold,
            wal_bytes,
            levels: level_stats,
        })
    }

    // Lower thresholds flush sooner. tabula-scope uses this so flushes and compactions
    // happen after a few hundred writes instead of 4 MB worth.
    pub fn with_flush_threshold(mut self, bytes: usize) -> Self {
        self.flush_threshold = bytes;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    // Leaves the engine exactly as a killed process would: whatever is in the MemTable
    // stays unflushed, the WAL is never synced or closed, and no destructor runs. The
    // one thing it does first is stop the compaction thread, which a real crash would
    // kill too. A bare mem::forget would leave it running against the same directory,
    // racing whatever Lsm gets opened there next.
    pub fn simulate_crash(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.compaction_thread.take() {
            let _ = handle.join();
        }
        std::mem::forget(self);
    }

    pub fn delete(&self, key: Vec<u8>) -> Result<(), LsmError> {
        {
            let mut wal = self.wal.lock().unwrap();
            wal.append(&WalEntry::Delete { key: key.clone() }, false)?;
        }

        let needs_flush = {
            let mut mem = self.mem.write().unwrap();
            mem.delete(key);
            mem.size_bytes() >= self.flush_threshold
        };

        if needs_flush {
            self.flush_memtable()?;
        }

        Ok(())
    }

    fn flush_memtable(&self) -> Result<(), LsmError> {
        let path = self.next_sstable_path();

        // Held for the whole flush, not just the MemTable swap below: if it were
        // released right after the swap, a concurrent set/delete could append a WAL
        // entry for data that's now sitting only in the fresh MemTable, and the
        // truncate at the end would wipe that entry out even though it was never
        // actually included in this flush - losing it permanently on a crash before
        // the next flush. Holding the lock the whole time blocks new WAL appends
        // until the old data is safely on disk and the WAL has been truncated to
        // match. Consistent lock order with set/delete (wal always acquired before
        // mem) avoids a deadlock between this and them.
        let mut wal = self.wal.lock().unwrap();

        // Swap the full MemTable out for an empty one, publishing it as the flushing
        // MemTable in the same step so reads never lose sight of it. The size check
        // is repeated here, under the lock: two writers can both see the threshold
        // crossed, and whichever gets here second would otherwise flush the handful
        // of writes that landed since, as a needless tiny (or empty) SSTable.
        let old_mem = {
            let mut mem = self.mem.write().unwrap();
            if mem.size_bytes() < self.flush_threshold {
                return Ok(());
            }
            let old = Arc::new(std::mem::replace(&mut *mem, MemTable::new()));
            *self.flushing.write().unwrap() = Some(Arc::clone(&old));
            old
        };

        old_mem.flush(&path)?;
        wal.truncate()?;
        drop(wal);

        // the file goes into L0 before the flushing MemTable is cleared, so a reader
        // that finds no flushing MemTable is guaranteed to find the file
        self.levels.write().unwrap().add_l0_file(path);
        *self.flushing.write().unwrap() = None;

        Ok(())
    }

    fn next_sstable_path(&self) -> PathBuf {
        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        self.dir.join(format!("l0_{unique_suffix}.sst"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env::temp_dir;
    use std::sync::Arc;
    use std::thread;

    fn test_dir(name: &str) -> PathBuf {
        let dir = temp_dir().join(format!("tabula_lsm_test_{name}"));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn set_then_get_returns_the_value() {
        let dir = test_dir("basic");
        let lsm = Lsm::open(&dir).unwrap();

        lsm.set(b"hello".to_vec(), b"world".to_vec()).unwrap();
        assert_eq!(lsm.get(b"hello").unwrap(), Some(b"world".to_vec()));
        assert_eq!(lsm.get(b"missing").unwrap(), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn delete_hides_the_key_even_before_any_flush() {
        let dir = test_dir("delete_in_memtable");
        let lsm = Lsm::open(&dir).unwrap();

        lsm.set(b"hello".to_vec(), b"world".to_vec()).unwrap();
        lsm.delete(b"hello".to_vec()).unwrap();
        assert_eq!(lsm.get(b"hello").unwrap(), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn set_survives_a_flush_to_l0() {
        let dir = test_dir("flush");
        let lsm = Lsm::open(&dir).unwrap();

        // exceed the flush threshold in one write so it flushes immediately
        lsm.set(b"big".to_vec(), vec![0u8; DEFAULT_FLUSH_THRESHOLD])
            .unwrap();
        lsm.set(b"after-flush".to_vec(), b"still works".to_vec())
            .unwrap();

        assert_eq!(
            lsm.get(b"big").unwrap(),
            Some(vec![0u8; DEFAULT_FLUSH_THRESHOLD])
        );
        assert_eq!(
            lsm.get(b"after-flush").unwrap(),
            Some(b"still works".to_vec())
        );

        {
            let levels = lsm.levels.read().unwrap();
            assert_eq!(
                levels.levels[0].len(),
                1,
                "the oversized set should have triggered exactly one L0 flush"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn delete_after_flush_shadows_the_flushed_value() {
        let dir = test_dir("delete_after_flush");
        let lsm = Lsm::open(&dir).unwrap();

        lsm.set(b"key".to_vec(), vec![0u8; DEFAULT_FLUSH_THRESHOLD])
            .unwrap();
        // "key" is now in an L0 SSTable, not the MemTable
        lsm.delete(b"key".to_vec()).unwrap();

        assert_eq!(lsm.get(b"key").unwrap(), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_replays_the_wal_after_a_restart() {
        let dir = test_dir("replay");
        {
            let lsm = Lsm::open(&dir).unwrap();
            lsm.set(b"hello".to_vec(), b"world".to_vec()).unwrap();
            // lsm dropped here without any explicit shutdown, simulating a restart
        }

        let reopened = Lsm::open(&dir).unwrap();
        assert_eq!(reopened.get(b"hello").unwrap(), Some(b"world".to_vec()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concurrent_writes_during_a_flush_are_not_lost_on_restart() {
        // regression test for the WAL truncate race: a write landing in the WAL
        // between another thread's MemTable swap and its post-flush truncate must
        // not be silently erased by that truncate
        let dir = test_dir("wal_race");
        let lsm = Arc::new(Lsm::open(&dir).unwrap());

        let flushing = lsm.clone();
        let flush_thread = thread::spawn(move || {
            flushing
                .set(b"big".to_vec(), vec![0u8; DEFAULT_FLUSH_THRESHOLD])
                .unwrap();
        });

        let writer = lsm.clone();
        let writer_thread = thread::spawn(move || {
            for i in 0..50 {
                writer
                    .set(format!("concurrent-{i}").into_bytes(), b"v".to_vec())
                    .unwrap();
            }
        });

        flush_thread.join().unwrap();
        writer_thread.join().unwrap();
        drop(lsm);

        let reopened = Lsm::open(&dir).unwrap();
        assert_eq!(
            reopened.get(b"big").unwrap(),
            Some(vec![0u8; DEFAULT_FLUSH_THRESHOLD])
        );
        for i in 0..50 {
            let key = format!("concurrent-{i}");
            assert_eq!(
                reopened.get(key.as_bytes()).unwrap(),
                Some(b"v".to_vec()),
                "{key} was lost across restart"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_thread_compacts_l0_without_being_called_directly() {
        let dir = test_dir("background_compaction");
        let lsm = Lsm::open(&dir).unwrap();

        // 4 oversized writes each individually trigger a flush, producing 4 L0 files -
        // needs_compaction's threshold - without ever calling compact() ourselves
        for i in 0..4 {
            lsm.set(
                format!("big-{i}").into_bytes(),
                vec![0u8; DEFAULT_FLUSH_THRESHOLD],
            )
            .unwrap();
        }

        // give the background thread a couple of poll cycles to notice and compact
        thread::sleep(COMPACTION_POLL_INTERVAL * 3);

        {
            let levels = lsm.levels.read().unwrap();
            assert!(
                levels.levels[0].is_empty(),
                "background thread should have compacted L0 away on its own"
            );
            assert_eq!(levels.levels[1].len(), 1);
        }

        // data must still be readable after the automatic compaction
        for i in 0..4 {
            let key = format!("big-{i}");
            assert_eq!(
                lsm.get(key.as_bytes()).unwrap(),
                Some(vec![0u8; DEFAULT_FLUSH_THRESHOLD])
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dropping_lsm_shuts_down_the_background_thread() {
        let dir = test_dir("clean_shutdown");
        let lsm = Lsm::open(&dir).unwrap();

        // Drop's join() blocks until the thread has actually exited; if shutdown
        // signaling were broken, this would hang instead of returning
        drop(lsm);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concurrent_writers_and_readers_1000_ops_each() {
        const WRITERS: usize = 4;
        const READERS: usize = 4;
        const OPS_PER_THREAD: usize = 1000;

        let dir = test_dir("stress");
        let lsm = Arc::new(Lsm::open(&dir).unwrap());

        // never written by any thread below: readers use this to prove they can never
        // observe torn/corrupted data, even while writers are mutating other keys
        // concurrently on the same locks
        lsm.set(b"baseline".to_vec(), b"stable-value".to_vec())
            .unwrap();

        let mut handles = Vec::new();

        // writers: each owns a disjoint key range, so the expected final state per key
        // is deterministic once every thread has finished, with no cross-writer races
        for writer_id in 0..WRITERS {
            let lsm = Arc::clone(&lsm);
            handles.push(thread::spawn(move || {
                for i in 0..OPS_PER_THREAD {
                    let key = format!("writer-{writer_id}-{i}").into_bytes();
                    let value = format!("value-{writer_id}-{i}").into_bytes();
                    lsm.set(key, value).unwrap();
                }
            }));
        }

        // readers: run concurrently with the writers above, repeatedly reading the
        // untouched baseline key (must always come back correct) and opportunistically
        // probing keys the writers may or may not have written yet (no assertion on
        // those beyond "must not panic", since that outcome is inherently racy)
        for reader_id in 0..READERS {
            let lsm = Arc::clone(&lsm);
            handles.push(thread::spawn(move || {
                for i in 0..OPS_PER_THREAD {
                    let baseline = lsm.get(b"baseline").unwrap();
                    assert_eq!(
                        baseline,
                        Some(b"stable-value".to_vec()),
                        "reader {reader_id} saw a corrupted baseline value on op {i}"
                    );

                    let probe_writer = i % WRITERS;
                    let probe_key = format!("writer-{probe_writer}-{i}").into_bytes();
                    lsm.get(&probe_key).unwrap();
                }
            }));
        }

        // .unwrap() here is the actual "assert no panics" check: if any spawned
        // closure panicked, join() returns Err and this unwrap fails the test
        for handle in handles {
            handle.join().unwrap();
        }

        // final state check: every write from every thread must be present with
        // exactly its expected value, now that all racing is done
        for writer_id in 0..WRITERS {
            for i in 0..OPS_PER_THREAD {
                let key = format!("writer-{writer_id}-{i}");
                let expected = format!("value-{writer_id}-{i}").into_bytes();
                assert_eq!(
                    lsm.get(key.as_bytes()).unwrap(),
                    Some(expected),
                    "{key} missing or wrong after all threads joined"
                );
            }
        }
        assert_eq!(
            lsm.get(b"baseline").unwrap(),
            Some(b"stable-value".to_vec())
        );

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_recovery_survives_mem_forget() {
        // M10 task 3: 500 writes, then simulate a crash - not a normal shutdown.
        // mem::forget skips Drop entirely (no background-thread signal, no join, no
        // WAL/file cleanup), unlike every other test's `drop(lsm)`/scope-exit, which
        // runs Drop and would mask exactly the kind of unclean-shutdown bug this test
        // exists to catch. The compaction thread this leaks is expected and
        // intentional here - joining it would defeat the point of the test.
        let dir = test_dir("crash_recovery");
        let lsm = Lsm::open(&dir).unwrap();

        let mut expected = Vec::new();
        for i in 0..500u32 {
            let key = format!("key-{i:05}").into_bytes();
            let value = format!("value-{i:05}").into_bytes();
            lsm.set(key.clone(), value.clone()).unwrap();
            expected.push((key, value));
        }

        std::mem::forget(lsm);

        let reopened = Lsm::open(&dir).unwrap();
        for (key, value) in &expected {
            assert_eq!(
                reopened.get(key).unwrap(),
                Some(value.clone()),
                "key {:?} missing or wrong after crash recovery",
                String::from_utf8_lossy(key)
            );
        }

        drop(reopened);
        std::fs::remove_dir_all(&dir).ok();
    }

    // Small enough that a few hundred short writes cross it, so these tests can produce
    // real flushes without 4 MB values.
    const SMALL_THRESHOLD: usize = 4 * 1024;

    fn fill(lsm: &Lsm, prefix: &str, count: u32) {
        for i in 0..count {
            lsm.set(
                format!("{prefix}-{i:05}").into_bytes(),
                format!("value-{i:05}").into_bytes(),
            )
            .unwrap();
        }
    }

    #[test]
    fn stats_track_the_memtable_and_wal_before_any_flush() {
        let dir = test_dir("stats_memtable");
        let lsm = Lsm::open(&dir).unwrap();
        lsm.set(b"a".to_vec(), b"1".to_vec()).unwrap();
        lsm.set(b"b".to_vec(), b"22".to_vec()).unwrap();
        lsm.delete(b"a".to_vec()).unwrap();

        let stats = lsm.stats().unwrap();
        assert_eq!(stats.memtable_entries, 2, "a delete overwrites, it doesn't add");
        assert_eq!(stats.memtable_bytes, 1 + b"__TOMBSTONE__".len() + 1 + 2);
        assert_eq!(stats.flush_threshold, DEFAULT_FLUSH_THRESHOLD);
        assert!(stats.wal_bytes > 0, "three appends must be in the WAL");
        assert!(stats.levels.iter().all(|files| files.is_empty()));

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stats_show_a_flushed_file_with_its_key_range_and_an_emptied_wal() {
        let dir = test_dir("stats_flush");
        let lsm = Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD);
        // each write is ~20 bytes, so 300 of them cross 4 KB exactly once
        fill(&lsm, "key", 300);

        let stats = lsm.stats().unwrap();
        assert_eq!(stats.levels[0].len(), 1, "exactly one flush expected");
        let file = &stats.levels[0][0];
        assert_eq!(file.bytes, std::fs::metadata(&file.path).unwrap().len());
        let (min, max) = file.key_range.clone().unwrap();
        assert_eq!(min, b"key-00000".to_vec());
        assert!(max.as_slice() > b"key-00100".as_slice());
        assert!(stats.memtable_bytes < SMALL_THRESHOLD, "flush must reset the MemTable");
        assert!(
            stats.wal_bytes < SMALL_THRESHOLD as u64,
            "flush must truncate the WAL; only post-flush writes may remain"
        );

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn traced_get_from_the_memtable_is_a_single_step() {
        let dir = test_dir("trace_memtable");
        let lsm = Lsm::open(&dir).unwrap();
        lsm.set(b"live".to_vec(), b"v".to_vec()).unwrap();
        lsm.set(b"dead".to_vec(), b"v".to_vec()).unwrap();
        lsm.delete(b"dead".to_vec()).unwrap();

        assert_eq!(
            lsm.get_traced(b"live").unwrap(),
            (Some(b"v".to_vec()), vec![TraceStep::MemTable { found: Found::Value }])
        );
        assert_eq!(
            lsm.get_traced(b"dead").unwrap(),
            (None, vec![TraceStep::MemTable { found: Found::Tombstone }])
        );
        assert_eq!(
            lsm.get_traced(b"never").unwrap(),
            (None, vec![TraceStep::MemTable { found: Found::Missing }])
        );

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn traced_get_walks_l0_newest_first_and_stops_at_a_tombstone() {
        let dir = test_dir("trace_tombstone");
        let lsm = Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD);

        // file A holds name = biruk
        lsm.set(b"name".to_vec(), b"biruk".to_vec()).unwrap();
        fill(&lsm, "pad-a", 300);
        // file B, newer, holds the tombstone
        lsm.delete(b"name".to_vec()).unwrap();
        fill(&lsm, "pad-b", 300);

        let stats = lsm.stats().unwrap();
        assert!(stats.levels[0].len() >= 2, "setup must flush at least twice");
        // "name" was the first write, so its value sits in the oldest L0 file
        let oldest = &stats.levels[0][0].path;

        let (value, trace) = lsm.get_traced(b"name").unwrap();
        assert_eq!(value, None, "the deleted value must not come back");
        assert_eq!(trace[0], TraceStep::MemTable { found: Found::Missing });

        let file_steps: Vec<_> = trace[1..]
            .iter()
            .map(|step| match step {
                TraceStep::File { level, path, read, found } => (*level, path, read, *found),
                other => panic!("expected a file step, got {other:?}"),
            })
            .collect();
        let paths: Vec<_> = file_steps.iter().map(|(_, p, _, _)| *p).collect();
        let mut newest_first = paths.clone();
        newest_first.sort_by(|a, b| b.cmp(a));
        assert_eq!(paths, newest_first, "L0 must be checked newest first");

        let (last, earlier) = file_steps.split_last().unwrap();
        assert_eq!(last.0, 0);
        assert_eq!(last.3, Found::Tombstone, "the walk must stop at the tombstone: {trace:?}");
        assert!(last.2.bloom_maybe && last.2.records_scanned >= 1);
        assert!(earlier.iter().all(|(_, _, _, found)| *found == Found::Missing));
        assert!(!paths.contains(&oldest), "the file holding the old value must never be read");

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn traced_get_for_an_absent_key_visits_every_file_and_finds_nothing() {
        let dir = test_dir("trace_absent");
        let lsm = Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD);
        fill(&lsm, "a", 300);
        fill(&lsm, "b", 300);
        let file_count: usize = lsm.stats().unwrap().levels.iter().map(Vec::len).sum();
        assert!(file_count >= 2);

        let (value, trace) = lsm.get_traced(b"zzz-not-here").unwrap();
        assert_eq!(value, None);
        assert_eq!(trace.len(), 1 + file_count);
        for step in &trace[1..] {
            assert!(matches!(step, TraceStep::File { found: Found::Missing, .. }));
        }

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn get_and_get_traced_always_agree() {
        let dir = test_dir("trace_agree");
        let lsm = Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD);
        fill(&lsm, "key", 900);
        for i in (0..900u32).step_by(50) {
            lsm.delete(format!("key-{i:05}").into_bytes()).unwrap();
        }
        for i in (0..1000u32).step_by(7) {
            let key = format!("key-{i:05}").into_bytes();
            assert_eq!(lsm.get(&key).unwrap(), lsm.get_traced(&key).unwrap().0, "key-{i:05}");
        }

        drop(lsm);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn simulate_crash_keeps_flushed_and_unflushed_writes_and_stops_compaction() {
        let dir = test_dir("simulate_crash");
        let lsm = Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD);
        fill(&lsm, "key", 1000); // several flushes, plus a tail still in the MemTable
        let before = lsm.stats().unwrap();
        assert!(before.memtable_entries > 0, "setup must leave unflushed writes");

        lsm.simulate_crash();

        // the old compaction thread must be gone: if it were still polling it could
        // rewrite these files under the next Lsm, so nothing may change in the
        // directory while no engine is open
        let listing = |dir: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let files_after_crash = listing(&dir);
        thread::sleep(COMPACTION_POLL_INTERVAL * 3);
        assert_eq!(listing(&dir), files_after_crash, "a crashed engine must not keep compacting");

        let reopened = Lsm::open(&dir).unwrap();
        let after = reopened.stats().unwrap();
        assert_eq!(after.memtable_entries, before.memtable_entries, "WAL replay must rebuild the MemTable");
        for i in 0..1000u32 {
            assert_eq!(
                reopened.get(format!("key-{i:05}").as_bytes()).unwrap(),
                Some(format!("value-{i:05}").into_bytes()),
                "key-{i:05} lost across the crash"
            );
        }

        drop(reopened);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_key_never_disappears_from_reads_while_its_memtable_is_being_flushed() {
        // Between the MemTable swap and the new file landing in L0, the flushed data
        // used to be in neither place, so a concurrent get briefly saw the key as
        // missing. Hammer that window: one writer forcing flushes, readers checking a
        // key that was written once, before any of it, and never touched again.
        let dir = test_dir("flush_read_gap");
        let lsm = Arc::new(Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD));
        let stop = Arc::new(AtomicBool::new(false));
        let misses = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let writer = {
            let (lsm, stop) = (Arc::clone(&lsm), Arc::clone(&stop));
            thread::spawn(move || {
                // the first write: lands in the first flush along with the filler
                lsm.set(b"anchor".to_vec(), b"here".to_vec()).unwrap();
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    lsm.set(format!("fill-{i:08}").into_bytes(), vec![b'x'; 64]).unwrap();
                    i += 1;
                }
            })
        };
        // let the anchor get written before readers start
        while lsm.get(b"anchor").unwrap().is_none() {
            thread::yield_now();
        }

        let readers: Vec<_> = (0..3)
            .map(|_| {
                let (lsm, stop, misses) = (Arc::clone(&lsm), Arc::clone(&stop), Arc::clone(&misses));
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if lsm.get(b"anchor").unwrap().is_none() {
                            misses.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();

        thread::sleep(Duration::from_secs(2));
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }

        let flushes: usize = lsm.stats().unwrap().levels.iter().map(Vec::len).sum();
        assert!(flushes > 0, "the writer must have forced flushes for this test to mean anything");
        assert_eq!(misses.load(Ordering::Relaxed), 0, "reads saw a written key as missing during a flush");

        drop(readers_done(lsm));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn readers_done(lsm: Arc<Lsm>) -> Lsm {
        Arc::try_unwrap(lsm).ok().expect("all threads joined")
    }

    #[test]
    fn racing_writers_never_flush_a_tiny_or_empty_memtable() {
        // Several writers can see the threshold crossed at once. Only the first one
        // to take the WAL lock may flush; the rest must find the fresh MemTable under
        // the threshold and back off, or they write near-empty SSTables (and a fully
        // empty one makes every later compaction fail).
        let dir = test_dir("racing_flushes");
        let lsm = Arc::new(Lsm::open(&dir).unwrap().with_flush_threshold(SMALL_THRESHOLD));
        let writers: Vec<_> = (0..6)
            .map(|w| {
                let lsm = Arc::clone(&lsm);
                thread::spawn(move || {
                    for i in 0..2000u32 {
                        lsm.set(format!("w{w}-{i:05}").into_bytes(), vec![b'v'; 16]).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }

        let stats = lsm.stats().unwrap();
        let l0 = &stats.levels[0];
        assert!(!l0.is_empty() || !stats.levels[1].is_empty(), "the writers must have flushed");
        for file in stats.levels.iter().flatten() {
            assert!(file.key_range.is_some(), "empty SSTable {:?}", file.path);
            assert!(
                file.bytes >= SMALL_THRESHOLD as u64,
                "{:?} is {} bytes, smaller than one full MemTable",
                file.path,
                file.bytes
            );
        }

        drop(readers_done(lsm));
        std::fs::remove_dir_all(&dir).ok();
    }
}
