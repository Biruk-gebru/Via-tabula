// What the user typed, parsed. Keys are single words; a set's value is everything after
// the key, spaces included, so `set greeting hello there` stores "hello there".

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Set { key: String, value: String },
    Get { key: String },
    Del { key: String },
    Load { count: u32, sequential: bool },
    Crash,
    Tear,
    Help,
    Quit,
}

pub const MAX_LOAD: u32 = 1_000_000;

pub const HELP: &[(&str, &str)] = &[
    ("set <key> <value>", "write a key"),
    ("get <key>", "read a key and trace the lookup"),
    ("del <key>", "delete a key (writes a tombstone)"),
    ("load <n>", "write n random keys to watch flushes and compaction"),
    ("load <n> seq", "write n keys in order, so each file covers its own key range"),
    ("crash", "kill the engine without cleanup, then reopen it"),
    ("tear", "crash halfway through a WAL write, then reopen it"),
    ("help", "show this list"),
    ("quit", "exit (or ctrl-c)"),
];

pub fn parse(line: &str) -> Result<Command, String> {
    let line = line.trim();
    let (word, rest) = match line.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (line, ""),
    };

    let one_key = |usage: &str| -> Result<String, String> {
        match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
            [key] => Ok(key.to_string()),
            _ => Err(format!("usage: {usage}")),
        }
    };
    let no_args = |cmd: Command| -> Result<Command, String> {
        if rest.is_empty() { Ok(cmd) } else { Err(format!("{word} takes no arguments")) }
    };

    match word.to_ascii_lowercase().as_str() {
        "" => Err("type a command, or help".to_string()),
        "set" | "put" => match rest.split_once(char::is_whitespace) {
            Some((key, value)) if !value.trim().is_empty() => Ok(Command::Set {
                key: key.to_string(),
                value: value.trim().to_string(),
            }),
            _ => Err("usage: set <key> <value>".to_string()),
        },
        "get" => one_key("get <key>").map(|key| Command::Get { key }),
        "del" | "delete" | "rm" => one_key("del <key>").map(|key| Command::Del { key }),
        "load" => {
            let usage = || format!("usage: load <n> [seq], with n from 1 to {MAX_LOAD}");
            let mut parts = rest.split_whitespace();
            let count = match parts.next().map(str::parse::<u32>) {
                Some(Ok(n)) if (1..=MAX_LOAD).contains(&n) => n,
                _ => return Err(usage()),
            };
            let sequential = match parts.next() {
                None => false,
                Some(mode) if mode.eq_ignore_ascii_case("seq") => true,
                Some(_) => return Err(usage()),
            };
            if parts.next().is_some() {
                return Err(usage());
            }
            Ok(Command::Load { count, sequential })
        }
        "crash" => no_args(Command::Crash),
        "tear" => no_args(Command::Tear),
        "help" | "?" => no_args(Command::Help),
        "quit" | "exit" | "q" => no_args(Command::Quit),
        other => Err(format!("unknown command '{other}', type help")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(key: &str, value: &str) -> Command {
        Command::Set { key: key.into(), value: value.into() }
    }

    #[test]
    fn set_keeps_spaces_inside_the_value() {
        assert_eq!(parse("set greeting hello there"), Ok(set("greeting", "hello there")));
        assert_eq!(parse("  set   k   v  "), Ok(set("k", "v")));
        assert_eq!(parse("put k v"), Ok(set("k", "v")));
    }

    #[test]
    fn set_without_a_value_is_an_error() {
        assert!(parse("set").is_err());
        assert!(parse("set k").is_err());
        assert!(parse("set k    ").is_err());
    }

    #[test]
    fn get_and_del_take_exactly_one_key() {
        assert_eq!(parse("get name"), Ok(Command::Get { key: "name".into() }));
        assert_eq!(parse("del name"), Ok(Command::Del { key: "name".into() }));
        assert_eq!(parse("delete name"), Ok(Command::Del { key: "name".into() }));
        assert!(parse("get").is_err());
        assert!(parse("get a b").is_err());
        assert!(parse("del").is_err());
    }

    #[test]
    fn command_words_are_case_insensitive_but_keys_are_not() {
        assert_eq!(parse("GET Name"), Ok(Command::Get { key: "Name".into() }));
        assert_eq!(parse("Crash"), Ok(Command::Crash));
    }

    #[test]
    fn load_needs_a_count_in_range() {
        assert_eq!(parse("load 500"), Ok(Command::Load { count: 500, sequential: false }));
        assert_eq!(parse("load 500 seq"), Ok(Command::Load { count: 500, sequential: true }));
        assert_eq!(parse("LOAD 7 SEQ"), Ok(Command::Load { count: 7, sequential: true }));
        assert_eq!(parse(&format!("load {MAX_LOAD}")), Ok(Command::Load { count: MAX_LOAD, sequential: false }));
        for bad in ["load", "load 0", "load -3", "load abc", "load 1.5", "load 5 random", "load 5 seq x", &format!("load {}", MAX_LOAD + 1)] {
            assert!(parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn argument_free_commands_reject_arguments() {
        assert_eq!(parse("crash"), Ok(Command::Crash));
        assert_eq!(parse("tear"), Ok(Command::Tear));
        assert_eq!(parse("help"), Ok(Command::Help));
        assert_eq!(parse("q"), Ok(Command::Quit));
        assert!(parse("crash now").is_err());
        assert!(parse("quit please").is_err());
    }

    #[test]
    fn empty_and_unknown_input_explain_themselves() {
        assert!(parse("").unwrap_err().contains("help"));
        assert!(parse("   ").unwrap_err().contains("help"));
        assert!(parse("frobnicate").unwrap_err().contains("frobnicate"));
    }

    #[test]
    fn every_help_entry_parses_as_written() {
        for (usage, _) in HELP {
            let example = usage
                .replace("<key>", "k")
                .replace("<value>", "v")
                .replace("<n>", "3");
            let example = example.split(" (").next().unwrap();
            assert!(parse(example).is_ok(), "help entry {usage:?} doesn't parse");
        }
    }
}
