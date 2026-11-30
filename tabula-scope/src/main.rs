mod app;
mod command;
mod ui;

use std::path::PathBuf;
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use app::App;

const TICK: Duration = Duration::from_millis(50);
const DEFAULT_FLUSH_KB: usize = 64;

const USAGE: &str = "usage: tabula-scope [DIR] [--flush-kb N]

  DIR           where the engine keeps its files (default: ./tabula-scope-data)
  --flush-kb N  flush the MemTable at N KB instead of 64, so you can watch it happen";

fn parse_args(args: impl Iterator<Item = String>) -> Result<(PathBuf, usize), String> {
    let mut dir = None;
    let mut flush_kb = DEFAULT_FLUSH_KB;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(USAGE.to_string()),
            "--flush-kb" => {
                let value = args.next().ok_or("--flush-kb needs a number")?;
                flush_kb = value
                    .parse()
                    .ok()
                    .filter(|kb| (1..=1024 * 1024).contains(kb))
                    .ok_or(format!("--flush-kb must be from 1 to 1048576, got {value}"))?;
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}\n\n{USAGE}")),
            path if dir.is_none() => dir = Some(PathBuf::from(path)),
            extra => return Err(format!("unexpected argument {extra}\n\n{USAGE}")),
        }
    }
    Ok((dir.unwrap_or_else(|| PathBuf::from("tabula-scope-data")), flush_kb * 1024))
}

fn main() {
    let (dir, flush_threshold) = match parse_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    let mut app = match App::open(&dir, flush_threshold) {
        Ok(app) => app,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);
    ratatui::restore();
    if let Err(e) = result {
        eprintln!("terminal error: {e}");
        std::process::exit(1);
    }
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    while !app.should_quit {
        terminal.draw(|frame| ui::draw(frame, app))?;
        if event::poll(TICK)? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => app.should_quit = true,
                    KeyCode::Char(c) => app.type_char(c),
                    KeyCode::Backspace => app.backspace(),
                    KeyCode::Enter => app.submit(),
                    KeyCode::Esc => app.clear_input(),
                    KeyCode::Up => app.history_prev(),
                    KeyCode::Down => app.history_next(),
                    _ => {}
                }
            }
        }
        app.tick();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn defaults_when_no_arguments() {
        assert_eq!(parse_args(args(&[])), Ok((PathBuf::from("tabula-scope-data"), 64 * 1024)));
    }

    #[test]
    fn dir_and_flush_size_in_either_order() {
        let expected = Ok((PathBuf::from("/tmp/x"), 8 * 1024));
        assert_eq!(parse_args(args(&["/tmp/x", "--flush-kb", "8"])), expected);
        assert_eq!(parse_args(args(&["--flush-kb", "8", "/tmp/x"])), expected);
    }

    #[test]
    fn bad_arguments_are_rejected_with_a_reason() {
        for bad in [
            &["--flush-kb"][..],
            &["--flush-kb", "0"],
            &["--flush-kb", "lots"],
            &["--wat"],
            &["a", "b"],
            &["--help"],
        ] {
            assert!(parse_args(args(bad)).is_err(), "{bad:?} should be rejected");
        }
    }
}
