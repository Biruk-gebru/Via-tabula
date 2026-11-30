use std::collections::{BTreeSet, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tabula::lsm::{Lsm, LsmStats, TraceStep, WAL_FILE_NAME};
use tabula::wal::WalEntry;

use crate::command::{self, Command, HELP};

const LOG_CAPACITY: usize = 500;
const HISTORY_CAPACITY: usize = 100;
// Writes per tick while a load runs. At the 50 ms tick that's ~5k writes a second, slow
// enough to watch the MemTable fill and fast enough not to be tedious.
pub const LOAD_PER_TICK: u32 = 250;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogKind {
    Info,
    Write,
    Flush,
    Compact,
    Crash,
    Recover,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogLine {
    pub at: Duration,
    pub kind: LogKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GetView {
    pub key: String,
    pub value: Option<Vec<u8>>,
    pub trace: Vec<TraceStep>,
}

struct Load {
    remaining: u32,
    total: u32,
    rng: u64,
    // Some(next key number) for a sequential load
    next_seq: Option<u64>,
}

const KEY_SPACE: u64 = 1_000_000;

pub struct App {
    dir: PathBuf,
    flush_threshold: usize,
    lsm: Option<Lsm>,
    started: Instant,
    pub input: String,
    history: Vec<String>,
    history_pos: Option<usize>,
    pub log: VecDeque<LogLine>,
    pub last_get: Option<GetView>,
    pub stats: Option<LsmStats>,
    load: Option<Load>,
    load_seed: u64,
    op_times: VecDeque<Instant>,
    seen_l0: BTreeSet<PathBuf>,
    seen_l1: BTreeSet<PathBuf>,
    pub flushes: usize,
    pub compactions: usize,
    pub crashes: usize,
    pub should_quit: bool,
}

// Short display name for an SSTable: level plus the microsecond digits of its
// nanosecond timestamp. Not the last digits: macOS clocks only tick in microseconds, so
// there every timestamp ends in 000 and the last 4 digits collide constantly.
pub fn short_name(path: &Path) -> String {
    let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("?");
    match name.split_once('_') {
        Some((level, stamp)) if stamp.len() >= 9 => {
            format!("{level}_…{}", &stamp[stamp.len() - 9..stamp.len() - 3])
        }
        _ => name.to_string(),
    }
}

pub fn human_bytes(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

impl App {
    pub fn open(dir: &Path, flush_threshold: usize) -> Result<Self, String> {
        let lsm = Lsm::open(dir)
            .map_err(|e| format!("could not open {}: {e:?}", dir.display()))?
            .with_flush_threshold(flush_threshold);
        let mut app = App {
            dir: dir.to_path_buf(),
            flush_threshold,
            lsm: Some(lsm),
            started: Instant::now(),
            input: String::new(),
            history: Vec::new(),
            history_pos: None,
            log: VecDeque::new(),
            last_get: None,
            stats: None,
            load: None,
            load_seed: 0x9E37_79B9_7F4A_7C15,
            op_times: VecDeque::new(),
            seen_l0: BTreeSet::new(),
            seen_l1: BTreeSet::new(),
            flushes: 0,
            compactions: 0,
            crashes: 0,
            should_quit: false,
        };
        // files already on disk from an earlier session aren't news
        app.refresh_stats(false);
        let files: usize = app.stats.iter().flat_map(|s| &s.levels).map(Vec::len).sum();
        let keys = app.stats.as_ref().map_or(0, |s| s.memtable_entries);
        app.push(
            LogKind::Info,
            format!(
                "opened {} ({files} SSTables, {keys} keys replayed from the WAL), flush at {}. type help",
                dir.display(),
                human_bytes(flush_threshold as u64)
            ),
        );
        Ok(app)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn flush_threshold(&self) -> usize {
        self.flush_threshold
    }

    pub fn ops_per_sec(&self) -> usize {
        self.op_times.len()
    }

    pub fn load_progress(&self) -> Option<(u32, u32)> {
        self.load.as_ref().map(|l| (l.total - l.remaining, l.total))
    }

    fn lsm(&self) -> &Lsm {
        self.lsm.as_ref().expect("lsm is only None inside crash()")
    }

    fn push(&mut self, kind: LogKind, text: impl Into<String>) {
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(LogLine { at: self.started.elapsed(), kind, text: text.into() });
    }

    fn record_op(&mut self) {
        self.op_times.push_back(Instant::now());
    }

    // --- input -------------------------------------------------------------------

    pub fn type_char(&mut self, c: char) {
        self.input.push(c);
        self.history_pos = None;
    }

    pub fn backspace(&mut self) {
        self.input.pop();
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.history_pos = None;
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = match self.history_pos {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.history_pos = Some(pos);
        self.input = self.history[pos].clone();
    }

    pub fn history_next(&mut self) {
        match self.history_pos {
            Some(p) if p + 1 < self.history.len() => {
                self.history_pos = Some(p + 1);
                self.input = self.history[p + 1].clone();
            }
            _ => self.clear_input(),
        }
    }

    pub fn submit(&mut self) {
        let line = std::mem::take(&mut self.input);
        self.history_pos = None;
        if line.trim().is_empty() {
            return;
        }
        if self.history.last() != Some(&line) {
            if self.history.len() == HISTORY_CAPACITY {
                self.history.remove(0);
            }
            self.history.push(line.clone());
        }
        match command::parse(&line) {
            Ok(cmd) => self.run(cmd),
            Err(msg) => self.push(LogKind::Error, msg),
        }
    }

    // --- commands ----------------------------------------------------------------

    pub fn run(&mut self, cmd: Command) {
        match cmd {
            Command::Set { key, value } => {
                let result = self.lsm().set(key.clone().into_bytes(), value.clone().into_bytes());
                match result {
                    Ok(()) => {
                        self.record_op();
                        self.push(LogKind::Write, format!("set {key} = {value}"));
                    }
                    Err(e) => self.push(LogKind::Error, format!("set {key} failed: {e:?}")),
                }
            }
            Command::Del { key } => match self.lsm().delete(key.clone().into_bytes()) {
                Ok(()) => {
                    self.record_op();
                    self.push(LogKind::Write, format!("del {key} (tombstone written)"));
                }
                Err(e) => self.push(LogKind::Error, format!("del {key} failed: {e:?}")),
            },
            Command::Get { key } => match self.lsm().get_traced(key.as_bytes()) {
                Ok((value, trace)) => {
                    self.record_op();
                    let shown = match &value {
                        Some(v) => String::from_utf8_lossy(v).into_owned(),
                        None => "(not found)".to_string(),
                    };
                    self.push(LogKind::Info, format!("get {key} -> {shown}"));
                    self.last_get = Some(GetView { key, value, trace });
                }
                Err(e) => self.push(LogKind::Error, format!("get {key} failed: {e:?}")),
            },
            Command::Load { count, sequential } => {
                let seed = xorshift(&mut self.load_seed) | 1;
                let next_seq = sequential.then(|| seed % KEY_SPACE);
                self.load = Some(Load { remaining: count, total: count, rng: seed, next_seq });
                let kind = if sequential { "sequential" } else { "random" };
                self.push(LogKind::Info, format!("loading {count} {kind} keys"));
            }
            Command::Crash => self.crash(false),
            Command::Tear => self.crash(true),
            Command::Help => {
                for (usage, what) in HELP {
                    self.push(LogKind::Info, format!("{usage:<20} {what}"));
                }
            }
            Command::Quit => self.should_quit = true,
        }
        self.refresh_stats(true);
    }

    // Kills the engine the way a crashed process would, optionally in the middle of a
    // WAL append, then reopens it from the same directory and reports what recovery
    // did. A running load stops, the same way it would if its process died.
    fn crash(&mut self, torn: bool) {
        let before = self.lsm().stats().ok();
        if let Some(load) = self.load.take() {
            self.push(
                LogKind::Crash,
                format!("load interrupted at {}/{}", load.total - load.remaining, load.total),
            );
        }

        self.lsm.take().expect("lsm present").simulate_crash();
        self.crashes += 1;

        let wal_path = self.dir.join(WAL_FILE_NAME);
        let mut torn_bytes = 0;
        if torn {
            // the first 2/3 of a real entry: what's on disk when the power goes out
            // partway through an append
            let entry = WalEntry::Put { key: b"torn-write".to_vec(), value: b"never-finished".to_vec() }.encode();
            let partial = &entry[..entry.len() * 2 / 3];
            let appended = OpenOptions::new()
                .append(true)
                .open(&wal_path)
                .and_then(|mut f| f.write_all(partial));
            match appended {
                Ok(()) => torn_bytes = partial.len() as u64,
                Err(e) => self.push(LogKind::Error, format!("could not tear the WAL: {e}")),
            }
            self.push(
                LogKind::Crash,
                format!("mid-write: only {torn_bytes} of {} bytes of the next WAL entry reached disk", entry.len()),
            );
        } else {
            self.push(LogKind::Crash, "no flush, no clean shutdown, MemTable gone");
        }
        let wal_on_disk = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

        match Lsm::open(&self.dir) {
            Ok(lsm) => {
                self.lsm = Some(lsm.with_flush_threshold(self.flush_threshold));
                self.refresh_stats(false);
                let after = self.stats.clone();
                let keys = after.as_ref().map_or(0, |s| s.memtable_entries);
                let wal_now = after.as_ref().map_or(0, |s| s.wal_bytes);
                let mut text = format!("WAL replayed, {keys} keys back in the MemTable");
                if let Some(before) = before {
                    text += &format!(" ({} before)", before.memtable_entries);
                }
                let trimmed = wal_on_disk.saturating_sub(wal_now);
                if trimmed > 0 {
                    text += &format!(", trimmed {trimmed} torn bytes");
                }
                self.push(LogKind::Recover, text);
            }
            Err(e) => {
                // nothing sensible to show without an engine; report and stop
                self.push(LogKind::Error, format!("reopen failed: {e:?}"));
                self.should_quit = true;
            }
        }
    }

    // --- time --------------------------------------------------------------------

    // Called once per frame: advances a running load, refreshes the stats, and turns
    // file changes into log lines.
    pub fn tick(&mut self) {
        if let Some(mut load) = self.load.take() {
            let batch = load.remaining.min(LOAD_PER_TICK);
            let mut failed = None;
            let wal_path = self.dir.join(WAL_FILE_NAME);
            let wal_len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            let mut last_wal = wal_len(&wal_path);
            for _ in 0..batch {
                let n = xorshift(&mut load.rng);
                let key_number = match load.next_seq.as_mut() {
                    Some(next) => {
                        let k = *next % KEY_SPACE;
                        *next += 1;
                        k
                    }
                    None => n % KEY_SPACE,
                };
                let key = format!("user:{key_number:06}");
                let value = format!("v{:016x}", n);
                if let Err(e) = self.lsm().set(key.into_bytes(), value.into_bytes()) {
                    failed = Some(e);
                    break;
                }
                self.record_op();
                load.remaining -= 1;
                // A flush inside set() is synchronous and truncates the WAL, so a
                // shrinking WAL means one just happened. Announcing it right away, not
                // at the end of the batch, keeps compaction from merging the new file
                // away before it was ever seen. One metadata call per write is far
                // cheaper than stats(), which opens every SSTable.
                let now = wal_len(&wal_path);
                if now < last_wal {
                    self.refresh_stats(true);
                }
                last_wal = now;
            }
            match failed {
                Some(e) => self.push(LogKind::Error, format!("load stopped: {e:?}")),
                None if load.remaining == 0 => {
                    self.push(LogKind::Write, format!("loaded {} keys", load.total))
                }
                None => self.load = Some(load),
            }
        }

        let cutoff = Instant::now() - Duration::from_secs(1);
        while self.op_times.front().is_some_and(|t| *t < cutoff) {
            self.op_times.pop_front();
        }
        self.refresh_stats(true);
    }

    // Re-reads the engine's stats. With announce, files that appeared or disappeared
    // since last time become flush and compaction log lines. A file that is flushed and
    // compacted away between two refreshes is never seen; the per-write check in tick
    // keeps that from happening during a load.
    fn refresh_stats(&mut self, announce: bool) {
        let stats = match self.lsm().stats() {
            Ok(s) => s,
            Err(e) => {
                self.push(LogKind::Error, format!("stats failed: {e:?}"));
                return;
            }
        };
        let level = |i: usize| -> BTreeSet<PathBuf> {
            stats.levels.get(i).into_iter().flatten().map(|f| f.path.clone()).collect()
        };
        let (l0, l1) = (level(0), level(1));

        if announce {
            let size = |path: &PathBuf| {
                stats.levels.iter().flatten().find(|f| &f.path == path).map_or(0, |f| f.bytes)
            };
            let new_l1: Vec<_> = l1.difference(&self.seen_l1).cloned().collect();
            let gone_l0 = self.seen_l0.difference(&l0).count();
            let gone_l1 = self.seen_l1.difference(&l1).count();
            for path in l0.difference(&self.seen_l0).cloned().collect::<Vec<_>>() {
                let text = format!("MemTable -> {} ({}), WAL truncated", short_name(&path), human_bytes(size(&path)));
                self.flushes += 1;
                self.push(LogKind::Flush, text);
            }
            if !new_l1.is_empty() || gone_l0 > 0 {
                let outputs: Vec<String> = new_l1
                    .iter()
                    .map(|p| format!("{} ({})", short_name(p), human_bytes(size(p))))
                    .collect();
                self.compactions += 1;
                let text = format!(
                    "{gone_l0} L0 + {gone_l1} L1 merged -> {}",
                    if outputs.is_empty() { "nothing".to_string() } else { outputs.join(", ") }
                );
                self.push(LogKind::Compact, text);
            }
        }

        self.seen_l0 = l0;
        self.seen_l1 = l1;
        self.stats = Some(stats);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tabula::lsm::Found;

    const SMALL: usize = 8 * 1024;

    fn app(name: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tabula_scope_app_{name}"));
        std::fs::remove_dir_all(&dir).ok();
        (App::open(&dir, SMALL).unwrap(), dir)
    }

    fn type_line(app: &mut App, line: &str) {
        for c in line.chars() {
            app.type_char(c);
        }
        app.submit();
    }

    fn logged(app: &App, kind: LogKind) -> Vec<String> {
        app.log.iter().filter(|l| l.kind == kind).map(|l| l.text.clone()).collect()
    }

    fn run_load(app: &mut App, count: u32) {
        run_load_cmd(app, &format!("load {count}"));
    }

    fn run_load_cmd(app: &mut App, line: &str) {
        type_line(app, line);
        let mut ticks = 0;
        while app.load_progress().is_some() {
            app.tick();
            ticks += 1;
            assert!(ticks < 10_000, "load never finished");
        }
    }

    // compaction runs on the engine's own thread every 200 ms; tick until it shows up
    fn wait_for(app: &mut App, what: impl Fn(&App) -> bool) {
        for _ in 0..60 {
            app.tick();
            if what(app) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("condition never became true; log: {:#?}", app.log);
    }

    #[test]
    fn set_then_get_shows_the_value_and_a_memtable_trace() {
        let (mut app, dir) = app("set_get");
        type_line(&mut app, "set name biruk gebru");
        type_line(&mut app, "get name");

        let view = app.last_get.clone().unwrap();
        assert_eq!(view.key, "name");
        assert_eq!(view.value, Some(b"biruk gebru".to_vec()));
        assert_eq!(view.trace, vec![TraceStep::MemTable { found: Found::Value }]);
        assert!(logged(&app, LogKind::Write).iter().any(|l| l == "set name = biruk gebru"));
        assert_eq!(app.stats.as_ref().unwrap().memtable_entries, 1);
        assert_eq!(app.ops_per_sec(), 2);

        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn del_makes_get_report_a_tombstone() {
        let (mut app, dir) = app("del");
        type_line(&mut app, "set k v");
        type_line(&mut app, "del k");
        type_line(&mut app, "get k");
        let view = app.last_get.clone().unwrap();
        assert_eq!(view.value, None);
        assert_eq!(view.trace, vec![TraceStep::MemTable { found: Found::Tombstone }]);
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bad_input_is_logged_as_an_error_and_changes_nothing() {
        let (mut app, dir) = app("bad_input");
        type_line(&mut app, "set onlykey");
        type_line(&mut app, "explode");
        let errors = logged(&app, LogKind::Error);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(app.stats.as_ref().unwrap().memtable_entries, 0);
        assert!(!app.should_quit);
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_load_flushes_and_every_flush_is_logged_once() {
        let (mut app, dir) = app("load_flush");
        run_load(&mut app, 3000);

        assert!(logged(&app, LogKind::Write).iter().any(|l| l == "loaded 3000 keys"));
        let flushes = logged(&app, LogKind::Flush);
        // 3000 writes of ~29 bytes is ~85 KB; at 8 KB per flush that's about 10, minus
        // duplicate keys. Every L0 file ever created must have been announced, whether
        // or not compaction has merged it away since.
        assert!(flushes.len() >= 5, "{flushes:?}");
        assert_eq!(app.flushes, flushes.len());
        let mut names: Vec<_> = flushes.iter().map(|l| l.split_whitespace().nth(2).unwrap().to_string()).collect();
        let total = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), total, "a flush was announced twice: {flushes:?}");

        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_compaction_shows_up_in_the_log_and_leaves_l0_short() {
        let (mut app, dir) = app("compaction");
        run_load(&mut app, 3000);
        wait_for(&mut app, |a| {
            !logged(a, LogKind::Compact).is_empty() && a.stats.as_ref().unwrap().levels[0].len() < 4
        });
        let stats = app.stats.as_ref().unwrap();
        assert!(!stats.levels[1].is_empty(), "compaction must produce an L1 file");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_sequential_load_writes_consecutive_keys_so_files_cover_narrow_ranges() {
        let (mut app, dir) = app("load_seq");
        run_load_cmd(&mut app, "load 2000 seq");
        let stats = app.stats.clone().unwrap();
        let ranges: Vec<_> = stats.levels.iter().flatten().filter_map(|f| f.key_range.clone()).collect();
        assert!(!ranges.is_empty());
        let num = |k: &[u8]| -> u64 { String::from_utf8_lossy(&k[5..]).parse().unwrap() };
        // 2000 consecutive keys (wrapping at most once) means no file can span more
        // than ~2000 key numbers, unlike random keys that span the whole space
        for (lo, hi) in &ranges {
            let width = num(hi) - num(lo);
            assert!(width <= 2000 || width >= KEY_SPACE - 2000, "file spans {width} keys");
        }
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_keeps_every_write_and_reports_the_replay() {
        let (mut app, dir) = app("crash");
        run_load(&mut app, 1000);
        type_line(&mut app, "set survivor yes");
        let keys_before = app.stats.as_ref().unwrap().memtable_entries;
        assert!(keys_before > 0);

        type_line(&mut app, "crash");

        assert_eq!(logged(&app, LogKind::Crash).len(), 1);
        let recovered = logged(&app, LogKind::Recover);
        assert_eq!(recovered.len(), 1);
        assert!(
            recovered[0].contains(&format!("{keys_before} keys back")),
            "replay should rebuild the same MemTable: {recovered:?}"
        );
        assert!(!recovered[0].contains("trimmed"), "a clean crash leaves nothing to trim");
        type_line(&mut app, "get survivor");
        assert_eq!(app.last_get.as_ref().unwrap().value, Some(b"yes".to_vec()));

        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tear_trims_exactly_the_torn_bytes_and_later_writes_survive_another_crash() {
        let (mut app, dir) = app("tear");
        type_line(&mut app, "set before tear");
        type_line(&mut app, "tear");

        let entry_len = WalEntry::Put { key: b"torn-write".to_vec(), value: b"never-finished".to_vec() }
            .encode()
            .len();
        let torn = entry_len * 2 / 3;
        let recovered = logged(&app, LogKind::Recover);
        assert!(recovered[0].contains(&format!("trimmed {torn} torn bytes")), "{recovered:?}");
        assert_eq!(app.crashes, 1);
        type_line(&mut app, "get torn-write");
        assert_eq!(app.last_get.as_ref().unwrap().value, None, "a torn entry must not be replayed");

        // the Part 1 bug: writes after a torn tail must survive the next crash
        type_line(&mut app, "set after tear");
        type_line(&mut app, "crash");
        type_line(&mut app, "get after");
        assert_eq!(app.last_get.as_ref().unwrap().value, Some(b"tear".to_vec()));
        type_line(&mut app, "get before");
        assert_eq!(app.last_get.as_ref().unwrap().value, Some(b"tear".to_vec()));

        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_during_a_load_stops_the_load_and_keeps_what_was_written() {
        let (mut app, dir) = app("crash_mid_load");
        type_line(&mut app, "load 5000");
        app.tick();
        app.tick();
        assert_eq!(app.load_progress(), Some((2 * LOAD_PER_TICK, 5000)));
        type_line(&mut app, "crash");
        assert_eq!(app.load_progress(), None);
        assert!(logged(&app, LogKind::Crash)[0].contains(&format!("{}/5000", 2 * LOAD_PER_TICK)));
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reopening_a_directory_does_not_reannounce_old_files() {
        let (mut app, dir) = app("reopen");
        run_load(&mut app, 1500);
        drop(app);

        let mut again = App::open(&dir, SMALL).unwrap();
        again.tick();
        assert!(logged(&again, LogKind::Flush).is_empty());
        assert!(logged(&again, LogKind::Compact).is_empty());
        drop(again);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_recalls_previous_lines_in_order() {
        let (mut app, dir) = app("history");
        type_line(&mut app, "set a 1");
        type_line(&mut app, "get a");
        app.history_prev();
        assert_eq!(app.input, "get a");
        app.history_prev();
        assert_eq!(app.input, "set a 1");
        app.history_prev();
        assert_eq!(app.input, "set a 1", "stays at the oldest entry");
        app.history_next();
        assert_eq!(app.input, "get a");
        app.history_next();
        assert_eq!(app.input, "", "past the newest entry is an empty line");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quit_sets_the_flag() {
        let (mut app, dir) = app("quit");
        type_line(&mut app, "quit");
        assert!(app.should_quit);
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn short_names_and_sizes_read_well() {
        assert_eq!(short_name(Path::new("/x/l0_1732900000123456789.sst")), "l0_…123456");
        assert_eq!(short_name(Path::new("/x/l0_1732900000123456000.sst")), "l0_…123456", "macOS µs clock");
        assert_eq!(short_name(Path::new("/x/l1_12.sst")), "l1_12");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.0 MB");
    }
}
