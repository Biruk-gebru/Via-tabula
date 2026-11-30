use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use tabula::lsm::{FileStats, Found, LsmStats, TraceStep};

use crate::app::{App, GetView, LogKind, human_bytes, short_name};

const ACCENT: Color = Color::Green;
const MUTED: Color = Color::DarkGray;
const BAD: Color = Color::Red;
const L0_ROWS: usize = 5;

fn muted(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().fg(MUTED))
}

fn accent(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().fg(ACCENT))
}

fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .border_style(Style::new().fg(MUTED))
        .title(Span::styled(format!(" {title} "), Style::new().fg(Color::Gray)))
}

pub fn draw(frame: &mut Frame, app: &App) {
    let [title, engine, trace, log, input] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(L0_ROWS as u16 + 6),
        Constraint::Length(8),
        Constraint::Min(4),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    draw_title(frame, title, app);
    let [memory, disk] = Layout::horizontal([Constraint::Percentage(36), Constraint::Percentage(64)]).areas(engine);
    draw_memory(frame, memory, app);
    draw_disk(frame, disk, app.stats.as_ref());
    draw_trace(frame, trace, app.last_get.as_ref());
    draw_log(frame, log, app);
    draw_input(frame, input, app);
}

// Keeps the end of a path, which is the part that tells directories apart.
pub fn fit_left(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let tail: String = text.chars().skip(count - (width - 1)).collect();
    format!("…{tail}")
}

fn draw_title(frame: &mut Frame, area: Rect, app: &App) {
    let name = " tabula scope ";
    let settings = format!("   flush at {}, compact at 4 L0 files", human_bytes(app.flush_threshold() as u64));
    let room = (area.width as usize).saturating_sub(name.len() + settings.len() + 1);
    let line = Line::from(vec![
        Span::styled(name, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
        muted(format!(" {}{settings}", fit_left(&app.dir().display().to_string(), room))),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

// A text progress bar: `width` cells, the first `ratio` of them filled.
pub fn bar(ratio: f64, width: usize) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    "█".repeat(filled) + &"░".repeat(width - filled)
}

fn draw_memory(frame: &mut Frame, area: Rect, app: &App) {
    let inner_width = area.width.saturating_sub(2) as usize;
    let bar_width = inner_width.saturating_sub(2).max(1);
    let lines = match &app.stats {
        None => vec![Line::from(muted("no stats yet"))],
        Some(stats) => {
            let threshold = stats.flush_threshold as f64;
            let mem_ratio = stats.memtable_bytes as f64 / threshold;
            let wal_ratio = stats.wal_bytes as f64 / threshold;
            let mut lines = vec![
                Line::from(vec![
                    Span::raw(" MemTable  "),
                    muted(format!("{} keys, {} of {}", stats.memtable_entries, human_bytes(stats.memtable_bytes as u64), human_bytes(stats.flush_threshold as u64))),
                ]),
                Line::from(vec![Span::raw(" "), accent(bar(mem_ratio, bar_width))]),
                Line::from(vec![Span::raw(" WAL       "), muted(human_bytes(stats.wal_bytes))]),
                Line::from(vec![Span::raw(" "), accent(bar(wal_ratio, bar_width))]),
            ];
            lines.push(Line::raw(""));
            let mut status = vec![muted(format!(" {} ops/s", app.ops_per_sec()))];
            if let Some((done, total)) = app.load_progress() {
                status.push(accent(format!("   loading {done}/{total}")));
            }
            lines.push(Line::from(status));
            lines.push(Line::from(muted(format!(
                " {} flushes, {} compactions, {} crashes",
                app.flushes, app.compactions, app.crashes
            ))));
            lines
        }
    };
    frame.render_widget(Paragraph::new(lines).block(panel("memory")), area);
}

// Where a key sits between `lo` and `hi`, from 0 to 1. Keys are compared as their first
// 8 bytes read as a big-endian number, which keeps byte order and is plenty of
// resolution for a bar a few dozen cells wide.
pub fn key_position(key: &[u8], lo: &[u8], hi: &[u8]) -> f64 {
    let n = |k: &[u8]| {
        let mut buf = [0u8; 8];
        let len = k.len().min(8);
        buf[..len].copy_from_slice(&k[..len]);
        u64::from_be_bytes(buf) as f64
    };
    let (lo, hi, key) = (n(lo), n(hi), n(key));
    if hi <= lo { 0.0 } else { ((key - lo) / (hi - lo)).clamp(0.0, 1.0) }
}

// The cells a file's key range covers on a bar `width` wide, always at least one.
pub fn span_cells(range: &(Vec<u8>, Vec<u8>), lo: &[u8], hi: &[u8], width: usize) -> (usize, usize) {
    let last = width.saturating_sub(1) as f64;
    let start = (key_position(&range.0, lo, hi) * last).round() as usize;
    let end = (key_position(&range.1, lo, hi) * last).round() as usize;
    (start, end.max(start))
}

fn range_bar(files: &[&FileStats], lo: &[u8], hi: &[u8], width: usize) -> Vec<Span<'static>> {
    let mut cells: Vec<Option<usize>> = vec![None; width];
    for (i, file) in files.iter().enumerate() {
        if let Some(range) = &file.key_range {
            let (start, end) = span_cells(range, lo, hi, width);
            for cell in &mut cells[start..=end.min(width - 1)] {
                *cell = Some(i);
            }
        }
    }
    // alternate shades so neighbouring L1 files read as separate blocks
    cells
        .into_iter()
        .map(|c| match c {
            None => muted("·"),
            Some(i) if i % 2 == 0 => accent("█"),
            Some(_) => Span::styled("█", Style::new().fg(Color::Cyan)),
        })
        .collect()
}

fn draw_disk(frame: &mut Frame, area: Rect, stats: Option<&LsmStats>) {
    let Some(stats) = stats else {
        frame.render_widget(Paragraph::new(muted(" no stats yet")).block(panel("disk")), area);
        return;
    };
    let l0: Vec<&FileStats> = stats.levels.first().map(|f| f.iter().rev().collect()).unwrap_or_default();
    let l1: Vec<&FileStats> = stats.levels.get(1).map(|f| f.iter().collect()).unwrap_or_default();

    let ranges: Vec<&(Vec<u8>, Vec<u8>)> = l0.iter().chain(&l1).filter_map(|f| f.key_range.as_ref()).collect();
    let lo = ranges.iter().map(|r| r.0.clone()).min().unwrap_or_default();
    let hi = ranges.iter().map(|r| r.1.clone()).max().unwrap_or_default();

    const LABEL: usize = 15;
    const SIZE: usize = 10;
    let width = (area.width.saturating_sub(2) as usize).saturating_sub(LABEL + SIZE + 1).max(4);

    let mut lines = vec![Line::from(vec![
        Span::raw(" L0 "),
        muted(format!("{} files, newest on top, ranges may overlap", l0.len())),
    ])];
    if l0.is_empty() {
        lines.push(Line::from(muted("   (empty)")));
    }
    for file in l0.iter().take(L0_ROWS - 1) {
        let mut spans = vec![muted(format!("   {:<width$}", short_name(&file.path), width = LABEL - 3))];
        spans.extend(range_bar(&[file], &lo, &hi, width));
        spans.push(muted(format!(" {:>width$}", human_bytes(file.bytes), width = SIZE)));
        lines.push(Line::from(spans));
    }
    if l0.len() > L0_ROWS - 1 {
        lines.push(Line::from(muted(format!("   +{} more", l0.len() - (L0_ROWS - 1)))));
    }

    let l1_bytes: u64 = l1.iter().map(|f| f.bytes).sum();
    let mut l1_line = vec![Span::raw(format!(" {:<width$}", format!("L1 ×{}", l1.len()), width = LABEL - 1))];
    if l1.is_empty() {
        l1_line.push(muted("(empty)"));
    } else {
        l1_line.extend(range_bar(&l1, &lo, &hi, width));
        l1_line.push(muted(format!(" {:>width$}", human_bytes(l1_bytes), width = SIZE)));
    }
    lines.push(Line::from(l1_line));

    if !ranges.is_empty() {
        let lo_s = String::from_utf8_lossy(&lo).into_owned();
        let hi_s = String::from_utf8_lossy(&hi).into_owned();
        let gap = width.saturating_sub(lo_s.chars().count() + hi_s.chars().count());
        lines.push(Line::from(muted(format!("{:LABEL$}{lo_s}{}{hi_s}", "", " ".repeat(gap)))));
    }

    frame.render_widget(Paragraph::new(lines).block(panel("disk")), area);
}

pub fn trace_lines(view: &GetView) -> Vec<Line<'static>> {
    let answer = match &view.value {
        Some(v) => accent(String::from_utf8_lossy(v).into_owned()),
        None => muted("(not found)"),
    };
    let mut lines = vec![Line::from(vec![Span::raw(format!(" get {} -> ", view.key)), answer])];

    let outcome = |found: Found| match found {
        Found::Value => accent("found value"),
        Found::Tombstone => Span::styled("found tombstone, key is deleted", Style::new().fg(Color::Yellow)),
        Found::Missing => muted("not here"),
    };

    // consecutive files the Bloom filter ruled out collapse into one line, so a lookup
    // past many L0 files still fits the panel
    let mut steps = view.trace.iter().peekable();
    while let Some(step) = steps.next() {
        let line = match step {
            TraceStep::MemTable { found } => Line::from(vec![muted("   memtable           "), outcome(*found)]),
            TraceStep::Flushing { found } => Line::from(vec![muted("   memtable (flushing) "), outcome(*found)]),
            TraceStep::File { level, path, read, .. } if !read.bloom_maybe => {
                let mut skipped = vec![short_name(path)];
                while let Some(TraceStep::File { level: l, path, read, .. }) = steps.peek() {
                    if read.bloom_maybe || l != level {
                        break;
                    }
                    skipped.push(short_name(path));
                    steps.next();
                }
                if skipped.len() == 1 {
                    Line::from(vec![
                        muted(format!("   L{level} {:<16}", skipped[0])),
                        muted("bloom: no, skipped without reading"),
                    ])
                } else {
                    Line::from(vec![
                        muted(format!("   L{level} {:<16}", format!("{} files", skipped.len()))),
                        muted(format!("bloom: no for all of them, skipped ({})", skipped.join(", "))),
                    ])
                }
            }
            TraceStep::File { level, path, read, found } => {
                let mut spans = vec![muted(format!("   L{level} {:<16}", short_name(path)))];
                {
                    spans.push(Span::raw("bloom: maybe -> "));
                    match read.start_offset {
                        None => spans.push(muted("index: sorts before the first key -> ")),
                        Some(offset) => spans.push(Span::raw(format!(
                            "seek byte {offset} -> scanned {} record{} -> ",
                            read.records_scanned,
                            if read.records_scanned == 1 { "" } else { "s" }
                        ))),
                    }
                    spans.push(outcome(*found));
                }
                Line::from(spans)
            }
        };
        lines.push(line);
    }
    lines
}

fn draw_trace(frame: &mut Frame, area: Rect, view: Option<&GetView>) {
    let mut lines = match view {
        None => vec![Line::from(muted(" type get <key> to trace a lookup through the engine"))],
        Some(view) => trace_lines(view),
    };
    let room = area.height.saturating_sub(2) as usize;
    if lines.len() > room && room > 0 {
        let hidden = lines.len() - room + 1;
        lines.truncate(room - 1);
        lines.push(Line::from(muted(format!("   … {hidden} more steps"))));
    }
    frame.render_widget(Paragraph::new(lines).block(panel("last get")), area);
}

fn draw_log(frame: &mut Frame, area: Rect, app: &App) {
    let room = area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = app
        .log
        .iter()
        .skip(app.log.len().saturating_sub(room))
        .map(|entry| {
            let (label, color) = match entry.kind {
                LogKind::Info => ("info", Color::Gray),
                LogKind::Write => ("write", Color::Gray),
                LogKind::Flush => ("flush", ACCENT),
                LogKind::Compact => ("compact", Color::Cyan),
                LogKind::Crash => ("crash", BAD),
                LogKind::Recover => ("recover", Color::Yellow),
                LogKind::Error => ("error", BAD),
            };
            Line::from(vec![
                muted(format!(" {:>7.1}s ", entry.at.as_secs_f64())),
                Span::styled(format!("{label:<8}"), Style::new().fg(color)),
                Span::raw(entry.text.clone()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(panel("events")), area);
}

fn draw_input(frame: &mut Frame, area: Rect, app: &App) {
    let block = panel("set · get · del · load · crash · tear · help · quit");
    let line = Line::from(vec![accent(" > "), Span::raw(app.input.clone())]);
    frame.render_widget(Paragraph::new(line).block(block), area);
    let x = area.x + 4 + app.input.chars().count() as u16;
    if x < area.right().saturating_sub(1) {
        frame.set_cursor_position(Position::new(x, area.y + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::{Path, PathBuf};
    use tabula::sstable::reader::ReadTrace;

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn app(name: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tabula_scope_ui_{name}"));
        std::fs::remove_dir_all(&dir).ok();
        (App::open(&dir, 8 * 1024).unwrap(), dir)
    }

    fn type_line(app: &mut App, line: &str) {
        for c in line.chars() {
            app.type_char(c);
        }
        app.submit();
    }

    #[test]
    fn fit_left_keeps_the_end_of_long_paths() {
        assert_eq!(fit_left("/a/b/c", 10), "/a/b/c");
        assert_eq!(fit_left("/very/long/path/data", 8), "…th/data");
        assert_eq!(fit_left("/x", 0), "");
        assert_eq!(fit_left("/x", 1), "…");
    }

    #[test]
    fn bar_fills_proportionally_and_clamps() {
        assert_eq!(bar(0.0, 4), "░░░░");
        assert_eq!(bar(0.5, 4), "██░░");
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(7.3, 4), "████", "over the threshold still fits the bar");
        assert_eq!(bar(-1.0, 4), "░░░░");
    }

    #[test]
    fn key_positions_keep_byte_order() {
        assert_eq!(key_position(b"a", b"a", b"z"), 0.0);
        assert_eq!(key_position(b"z", b"a", b"z"), 1.0);
        let m = key_position(b"m", b"a", b"z");
        assert!(m > 0.4 && m < 0.6, "{m}");
        assert!(key_position(b"user:2", b"user:1", b"user:9") < key_position(b"user:5", b"user:1", b"user:9"));
        assert_eq!(key_position(b"k", b"k", b"k"), 0.0, "a single-key range must not divide by zero");
        assert_eq!(key_position(b"zzz", b"a", b"m"), 1.0, "outside the range clamps");
    }

    #[test]
    fn span_cells_cover_at_least_one_cell_and_stay_in_bounds() {
        let r = (b"m".to_vec(), b"m".to_vec());
        let (s, e) = span_cells(&r, b"a", b"z", 20);
        assert_eq!(s, e);
        let full = (b"a".to_vec(), b"z".to_vec());
        assert_eq!(span_cells(&full, b"a", b"z", 20), (0, 19));
    }

    #[test]
    fn empty_engine_renders_every_panel_and_the_hints() {
        let (app, dir) = app("empty");
        let s = screen(&app, 110, 32);
        for text in ["tabula scope", "memory", "disk", "last get", "events", "MemTable", "WAL", "L0", "(empty)", "type get <key>", "help"] {
            assert!(s.contains(text), "missing {text:?} in:\n{s}");
        }
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn after_a_load_the_disk_panel_shows_files_and_the_log_shows_flushes() {
        let (mut app, dir) = app("loaded");
        type_line(&mut app, "load 1200");
        while app.load_progress().is_some() {
            app.tick();
        }
        let s = screen(&app, 120, 34);
        assert!(s.contains("l0_…"), "no L0 file rows:\n{s}");
        assert!(s.contains("flush"), "no flush event:\n{s}");
        assert!(!s.contains("flush   flush"), "event label repeated in its text:\n{s}");
        assert!(s.contains(&format!("{} flushes", app.flushes)), "totals missing:\n{s}");
        assert!(s.contains("█"), "no bars drawn:\n{s}");
        assert!(s.contains("user:"), "key axis labels missing:\n{s}");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn trace_lines_explain_each_kind_of_stop() {
        let view = GetView {
            key: "name".into(),
            value: None,
            trace: vec![
                TraceStep::MemTable { found: Found::Missing },
                TraceStep::File {
                    level: 0,
                    path: Path::new("/d/l0_1732900000222222000.sst").into(),
                    read: ReadTrace::default(),
                    found: Found::Missing,
                },
                TraceStep::File {
                    level: 0,
                    path: Path::new("/d/l0_1732900000333333000.sst").into(),
                    read: ReadTrace { bloom_maybe: true, start_offset: Some(4096), records_scanned: 3 },
                    found: Found::Tombstone,
                },
                TraceStep::File {
                    level: 1,
                    path: Path::new("/d/l1_1732900000444444000.sst").into(),
                    read: ReadTrace { bloom_maybe: true, start_offset: None, records_scanned: 0 },
                    found: Found::Missing,
                },
            ],
        };
        let text: Vec<String> = trace_lines(&view).iter().map(|l| l.to_string()).collect();
        assert_eq!(text[0], " get name -> (not found)");
        assert!(text[1].contains("memtable") && text[1].contains("not here"));
        assert!(text[2].contains("L0 l0_…222222") && text[2].contains("bloom: no, skipped"), "{}", text[2]);
        assert!(text[3].contains("seek byte 4096 -> scanned 3 records -> found tombstone"), "{}", text[3]);
        assert!(text[4].contains("L1") && text[4].contains("sorts before the first key"));
    }

    #[test]
    fn consecutive_bloom_skips_collapse_into_one_line() {
        let skip = |stamp: &str| TraceStep::File {
            level: 0,
            path: PathBuf::from(format!("/d/l0_1732900000{stamp}000.sst")),
            read: ReadTrace::default(),
            found: Found::Missing,
        };
        let view = GetView {
            key: "k".into(),
            value: Some(b"v".to_vec()),
            trace: vec![
                TraceStep::MemTable { found: Found::Missing },
                skip("111111"),
                skip("222222"),
                skip("333333"),
                TraceStep::File {
                    level: 0,
                    path: PathBuf::from("/d/l0_1732900000444444000.sst"),
                    read: ReadTrace { bloom_maybe: true, start_offset: Some(0), records_scanned: 1 },
                    found: Found::Value,
                },
            ],
        };
        let text: Vec<String> = trace_lines(&view).iter().map(|l| l.to_string()).collect();
        assert_eq!(text.len(), 4, "{text:#?}");
        assert!(text[2].contains("3 files") && text[2].contains("l0_…111111, l0_…222222, l0_…333333"), "{}", text[2]);
        assert!(text[3].contains("l0_…444444") && text[3].contains("found value"));
    }

    #[test]
    fn l0_rows_fit_their_name_and_size_without_clipping() {
        let (mut app, dir) = app("l0_rows");
        type_line(&mut app, "load 400 seq");
        while app.load_progress().is_some() {
            app.tick();
        }
        assert!(!app.stats.as_ref().unwrap().levels[0].is_empty(), "setup needs an L0 file");
        let s = screen(&app, 120, 34);
        let row = s.lines().find(|l| l.contains("l0_…")).unwrap();
        assert!(row.contains(" KB") || row.contains(" B"), "size clipped: {row:?}");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_long_trace_is_cut_with_a_count_instead_of_overflowing() {
        let (mut app, dir) = app("long_trace");
        let mut trace = vec![TraceStep::MemTable { found: Found::Missing }];
        for i in 0..12 {
            trace.push(TraceStep::File {
                level: 0,
                path: PathBuf::from(format!("/d/l0_17329000001{i:02}000000.sst")),
                // Bloom "maybe" then not found: steps that can't collapse into one line
                read: ReadTrace { bloom_maybe: true, start_offset: Some(0), records_scanned: 2 },
                found: Found::Missing,
            });
        }
        app.last_get = Some(GetView { key: "k".into(), value: None, trace });
        let s = screen(&app, 110, 32);
        assert!(s.contains("more steps"), "{s}");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tiny_and_huge_terminals_do_not_panic() {
        let (mut app, dir) = app("sizes");
        type_line(&mut app, "set a 1");
        type_line(&mut app, "get a");
        for (w, h) in [(1, 1), (10, 5), (30, 12), (80, 24), (300, 120)] {
            screen(&app, w, h);
        }
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_input_line_echoes_what_is_typed() {
        let (mut app, dir) = app("input");
        for c in "get somekey".chars() {
            app.type_char(c);
        }
        let s = screen(&app, 100, 30);
        assert!(s.contains("> get somekey"), "{s}");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }
}
