// Profiling is a tricky game, since most tools don't profile just the code at hand but
// the whole process, and asking for more would need the process to have kernel-level
// access, which is very unsafe. So, three ways a microbenchmark can lie to you:
//
// 1. Tracking elapsed (wall-clock) time, while much of it can be spent with the
//    process asleep or blocked (e.g. waiting on a disk write's syscall) rather than
//    actually doing CPU work - a CPU-time profiler won't see that blocked time at all.
//
// 2. Profiling the whole harness, not just the code under test: the profiling loop
//    itself (criterion's own bootstrap-resampling, terminal formatting, etc.) creates
//    a huge blob of irrelevant data, which can lead you to "optimize" superficial code
//    that was never the actual bottleneck.
//
// 3. The compiler's optimizer silently deleting the benchmarked work entirely: if a
//    computed value is never used, the optimizer can notice and remove the whole
//    computation as dead code, so you end up benchmarking nothing. That's exactly why
//    every bench function below wraps its result in black_box(...) - without it,
//    cargo bench could report an impossibly fast, meaningless number.

// M9 baseline (cargo bench, real defaults: 100 samples, 3s warm-up, 5s measurement):
//   set_sequential_keys                ~51.3 µs
//   set_random_keys                    ~258.6 µs   (~5x slower than sequential - random
//                                                    keys force BTreeMap rebalancing all
//                                                    over the tree, sequential ones only
//                                                    ever insert at the current max)
//   get_key_present                    ~41.2 ns
//   get_key_absent_bloom_filter_path   ~42.9 ns    (identical because both were answered
//                                                    from the MemTable; see below)
//   memtable_flush_1000_keys           ~73.2 µs
//
// Flamegraph of memtable_flush_1000_keys (via a dedicated src/bin/profile_flush.rs
// loop, not the criterion harness itself - profiling `cargo bench` directly showed
// criterion's own bootstrap-resampling/formatting machinery as the top "hotspots",
// which is a real example of a profiler lying to you if misread) showed SsTableWriter
// ::add at 40.6% of flush's on-CPU time and a memmove at 15.6%, both from add()'s four
// separate write_all calls each copying into BufWriter's internal buffer on their own.
//
// Optimization attempt 1: combined add()'s four write_all calls into one (build the
// record in a reused buffer, write it once). Re-measured: no significant change
// (p = 0.47). Reason: BufWriter already batches writes internally regardless of
// userspace call count, and cargo flamegraph only samples on-CPU time - it can't see
// time a thread spends blocked waiting on a write() syscall, so it over-weighted the
// cheap userspace copies relative to their real share of wall-clock time.
//
// Optimization attempt 2: BufWriter's default capacity (8 KB) is smaller than a
// typical flush's data section (~30 KB for this benchmark), so its internal buffer
// already fills and triggers a real write() syscall multiple times per flush
// regardless of attempt 1's userspace batching. Raised it to 64 KB
// (WRITER_BUFFER_CAPACITY in sstable/writer.rs), aiming to collapse most flushes to a
// single real syscall. Re-measured: memtable_flush_1000_keys ~59.6 µs, a ~9.3% drop
// (p = 0.00, "Performance has improved"). This is the one that actually targeted the
// real bottleneck (syscall count, not userspace copy count).
//
// 4. A benchmark can skip the code it's named after. The two get benchmarks above
//    inserted 1000 keys (~14 KB), never reached the 4 MB flush threshold, and so never
//    touched an SSTable or its Bloom filter. The 42 ns gave it away: any file access
//    costs microseconds. Fixed by flushing the keys to disk before timing
//    (lsm_with_keys_on_disk):
//      get_key_present_on_disk          ~157 us
//      get_key_absent_on_disk           ~9.6 us     (~16x faster: the Bloom filter now
//                                                    skips the data scan for real)
//    Both still pay for opening the file and reading its footer, filter and index on
//    every call, since Lsm::get opens a fresh SsTableReader each time.
//
// M10 task 4: Wal::append sync=false vs sync=true (fdatasync after every write):
//   wal_append_sync_false   ~1.40 µs
//   wal_append_sync_true    ~3.99 ms    (~2,850x slower)
// sync=false only guarantees the entry reached the OS page cache; a power loss (not
// just a process crash) before the OS's next flush can lose it despite append already
// having returned Ok. sync=true blocks until fdatasync confirms it's physically on
// disk - real durability, at a real cost. ~2,850x isn't a rounding error: paying that
// on every single write only makes sense if losing the last few unflushed writes on a
// rare power failure would be worse than the throughput hit of syncing constantly to
// guard against it. Lsm::set/delete default to sync=false (unchanged behavior); a
// caller who needs the stronger guarantee can request sync=true per write.

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use std::path::PathBuf;

use tabula::lsm::Lsm;
use tabula::memtable::MemTable;
use tabula::wal::{Wal, WalEntry};

// Tiny deterministic PRNG (xorshift64) so the "random keys" benchmark is reproducible
// without pulling in the `rand` crate, matching this project's zero-dependency scope.
struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        Xorshift64(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn bench_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tabula_bench_{name}"));
    std::fs::remove_dir_all(&dir).ok();
    dir
}

fn bench_set_sequential(c: &mut Criterion) {
    let dir = bench_dir("set_sequential");
    let lsm = Lsm::open(&dir).unwrap();
    let mut i: u64 = 0;

    c.bench_function("set_sequential_keys", |b| {
        b.iter(|| {
            let key = format!("key-{i:020}").into_bytes();
            lsm.set(black_box(key), black_box(b"value".to_vec()))
                .unwrap();
            i += 1;
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

fn bench_set_random(c: &mut Criterion) {
    let dir = bench_dir("set_random");
    let lsm = Lsm::open(&dir).unwrap();
    let mut rng = Xorshift64::new(42);

    c.bench_function("set_random_keys", |b| {
        b.iter(|| {
            let key = format!("key-{:020}", rng.next_u64()).into_bytes();
            lsm.set(black_box(key), black_box(b"value".to_vec()))
                .unwrap();
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

// 1000 small keys are ~14 KB, far under the 4 MB flush threshold, so without the filler
// write below every key stays in the MemTable and both get benchmarks measure nothing but
// a BTreeMap lookup: the SSTable read path and its Bloom filter never run. That's how the
// original M9 numbers came out at ~42 ns for both. The filler pushes the MemTable over
// the threshold so the 1000 keys are flushed to an L0 file before timing starts.
fn lsm_with_keys_on_disk(name: &str) -> (PathBuf, Lsm) {
    let dir = bench_dir(name);
    let lsm = Lsm::open(&dir).unwrap();
    for i in 0..1000u32 {
        lsm.set(format!("key-{i:05}").into_bytes(), b"value".to_vec())
            .unwrap();
    }
    lsm.set(b"~filler".to_vec(), vec![0u8; 4 * 1024 * 1024])
        .unwrap();
    (dir, lsm)
}

fn bench_get_present(c: &mut Criterion) {
    let (dir, lsm) = lsm_with_keys_on_disk("get_present");

    c.bench_function("get_key_present_on_disk", |b| {
        b.iter(|| {
            black_box(lsm.get(black_box(b"key-00500")).unwrap());
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

fn bench_get_absent(c: &mut Criterion) {
    let (dir, lsm) = lsm_with_keys_on_disk("get_absent");

    // this key was never inserted, so the Bloom filter rejects it before the data scan
    c.bench_function("get_key_absent_on_disk", |b| {
        b.iter(|| {
            black_box(lsm.get(black_box(b"this-key-does-not-exist")).unwrap());
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

fn bench_memtable_flush(c: &mut Criterion) {
    let dir = bench_dir("flush");
    let path = dir.join("flush.sst");
    std::fs::create_dir_all(&dir).unwrap();

    c.bench_function("memtable_flush_1000_keys", |b| {
        b.iter_batched(
            // setup: build the MemTable outside the timed portion, so this benchmark
            // measures flush alone, not the writes leading up to it
            || {
                let mut mem = MemTable::new();
                for i in 0..1000u32 {
                    mem.set(format!("key-{i:05}").into_bytes(), b"value".to_vec());
                }
                mem
            },
            |mem| {
                mem.flush(black_box(&path)).unwrap();
            },
            BatchSize::SmallInput,
        );
    });

    std::fs::remove_dir_all(&dir).ok();
}

fn bench_wal_append_no_sync(c: &mut Criterion) {
    let dir = bench_dir("wal_no_sync");
    std::fs::create_dir_all(&dir).unwrap();
    let mut wal = Wal::open(&dir.join("wal.log")).unwrap();

    c.bench_function("wal_append_sync_false", |b| {
        b.iter(|| {
            wal.append(
                black_box(&WalEntry::Put {
                    key: b"key".to_vec(),
                    value: b"value".to_vec(),
                }),
                false,
            )
            .unwrap();
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

fn bench_wal_append_sync(c: &mut Criterion) {
    let dir = bench_dir("wal_sync");
    std::fs::create_dir_all(&dir).unwrap();
    let mut wal = Wal::open(&dir.join("wal.log")).unwrap();

    c.bench_function("wal_append_sync_true", |b| {
        b.iter(|| {
            wal.append(
                black_box(&WalEntry::Put {
                    key: b"key".to_vec(),
                    value: b"value".to_vec(),
                }),
                true,
            )
            .unwrap();
        });
    });

    std::fs::remove_dir_all(&dir).ok();
}

criterion_group!(
    benches,
    bench_set_sequential,
    bench_set_random,
    bench_get_present,
    bench_get_absent,
    bench_memtable_flush,
    bench_wal_append_no_sync,
    bench_wal_append_sync
);
criterion_main!(benches);
