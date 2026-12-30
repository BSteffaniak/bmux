//! What a companion that ended before it was ready said about why.
use std::{
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    path::Path,
};

/// How many of its last errors are told, and how many characters of each. The log also holds
/// paths and what programs wrote; whoever needs more finds it there.
const MOST_ERRORS: usize = 3;
const MOST_CHARACTERS: usize = 300;
/// How much of the end of the log is read for them.
const MOST_BYTES: u64 = 64 * 1024;

/// Where in the log at `path` what is written from now on begins: starts add to one log.
pub(super) fn log_end(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |log| log.len())
}

/// The last errors in the log at `path` from `begin` on, each on a line of its own that follows
/// a line break. Empty where there are none, or the log cannot be read.
pub(super) fn since(path: &Path, begin: u64) -> String {
    read(path, begin).map_or_else(|_| String::new(), |written| errors(&written))
}

fn read(path: &Path, begin: u64) -> std::io::Result<String> {
    let mut log = File::open(path)?;
    let end = log.metadata()?.len();
    log.seek(SeekFrom::Start(begin.max(end.saturating_sub(MOST_BYTES))))?;
    let mut written = Vec::new();
    log.take(MOST_BYTES).read_to_end(&mut written)?;
    Ok(String::from_utf8_lossy(&written).into_owned())
}

fn errors(written: &str) -> String {
    let mut lines = written.lines();
    let mut found = Vec::new();
    while let Some(line) = lines.next() {
        if line.starts_with("thread '") && line.contains(" panicked at ") {
            // Why is on the line after where.
            found.push(format!("{line} {}", lines.next().unwrap_or_default()));
        } else if is_error(line) {
            found.push(line.to_owned());
        }
    }
    let first = found.len().saturating_sub(MOST_ERRORS);
    found[first..]
        .iter()
        .map(|line| format!("\n  {}", shortened(line)))
        .collect()
}

/// Whether `line` is an error of the companion's own, of its log, or of the system that could
/// not load it.
fn is_error(line: &str) -> bool {
    line.starts_with("bmux error: ")
        || line.starts_with("bmux: ")
        || line.contains("error while loading shared libraries")
        || line
            .split_ascii_whitespace()
            .nth(1)
            .is_some_and(|level| level == "ERROR")
}

/// `line` without what would control a terminal, and not too long.
fn shortened(line: &str) -> String {
    let mut plain = line.trim().chars().filter(|one| !one.is_control());
    let mut short: String = plain.by_ref().take(MOST_CHARACTERS).collect();
    if plain.next().is_some() {
        short.push('…');
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_errors_are_told_and_only_the_last_ones() {
        let written = "\
2026-12-30T07:42:01.000001Z  WARN bmux_cli: a path nobody needs to see /home/someone\n\
2026-12-30T07:42:01.000002Z ERROR bmux_cli: first\n\
2026-12-30T07:42:01.000003Z ERROR bmux_cli: second\n\
thread 'main' (71) panicked at src/main.rs:1:2:\nthird\n\
output with an ERROR in it\n\
bmux error: \u{1b}[31mfourth\n";
        assert_eq!(
            errors(written),
            "\n  2026-12-30T07:42:01.000003Z ERROR bmux_cli: second\
             \n  thread 'main' (71) panicked at src/main.rs:1:2: third\
             \n  bmux error: [31mfourth"
        );
        assert_eq!(errors("nothing went wrong\n"), "");
    }

    #[test]
    fn a_long_error_is_cut() {
        let told = errors(&format!("bmux error: {}\n", "ä".repeat(5_000)));
        assert_eq!(told.chars().count(), "\n  ".len() + MOST_CHARACTERS + 1);
        assert!(told.ends_with('…'));
    }
}
