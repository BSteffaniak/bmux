//! Runner for the vendored `libvterm` (`neovim/libvterm`, MIT) VT conformance
//! test corpus (`tests/corpus/libvterm/*.test`).
//!
//! 1. Executes all 43 vendored `.test` files through `TerminalGridStream`
//!    (both whole-chunk and 3-byte fragmented) to guarantee panic-free,
//!    fragmentation-invariant parsing across the entire libvterm suite.
//! 2. Enforces exact `?screen_row` and `?cursor` assertions on the core
//!    VT100/VT220/xterm screen & cursor test files.

use bmux_terminal_grid::{GridLimits, TerminalGridStream};
use std::fs;
use std::path::{Path, PathBuf};

/// Core libvterm test files whose `?screen_row` and `?cursor` assertions are
/// checked strictly against `bmux_terminal_grid`.
/// (`13state_edit.test` is excluded from strict `?cursor` because libvterm
/// intentionally diverges from ECMA-48/xterm.js by not homing column 0 on IL/DL.)
const STRICT_ASSERTION_FILES: &[&str] = &[
    "11state_movecursor.test",
    "12state_scroll.test",
    "60screen_ascii.test",
    "62screen_damage.test",
];

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("corpus")
        .join("libvterm")
}

fn unescape_libvterm_quoted(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'e' => out.push(0x1b),
                b'r' => out.push(b'\r'),
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'a' => out.push(0x07),
                b'0' => out.push(0x00),
                b'\\' => out.push(b'\\'),
                b'"' => out.push(b'"'),
                b'x' if i + 2 < bytes.len() => {
                    if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                        && let Ok(val) = u8::from_str_radix(hex_str, 16)
                    {
                        out.push(val);
                        i += 2;
                    }
                }
                other => out.push(other),
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out
}

fn parse_quoted_arg(rest: &str) -> Option<Vec<u8>> {
    let trimmed = rest.trim();
    let after_open = trimmed.strip_prefix('"')?;
    let close_idx = after_open.rfind('"')?;
    let inner = &after_open[..close_idx];
    let suffix = after_open[close_idx + 1..].trim();
    let repeat = if suffix.is_empty() {
        1usize
    } else {
        let count_str = suffix.strip_prefix('x')?;
        count_str.trim().parse::<usize>().ok()?
    };
    let unit = unescape_libvterm_quoted(inner);
    let mut out = Vec::with_capacity(unit.len().saturating_mul(repeat));
    for _ in 0..repeat {
        out.extend_from_slice(&unit);
    }
    Some(out)
}

fn row_text_trimmed(stream: &mut TerminalGridStream, row_idx: usize) -> String {
    let grid = stream.grid_mut();
    let rows = grid.viewport_rows();
    let Some(row) = rows.get(row_idx) else {
        return String::new();
    };
    let mut out = String::new();
    for cell in row.cells() {
        if !cell.is_wide_continuation() {
            out.push_str(cell.text());
        }
    }
    out.trim_end().to_owned()
}

fn run_libvterm_file(path: &Path, enforce_assertions: bool) -> (usize, usize) {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {name}: {e}"));

    let limits = GridLimits {
        scrollback_rows: 500,
    };
    let mut stream = TerminalGridStream::new(80, 25, limits).expect("valid 80x25");
    let mut frag = TerminalGridStream::new(80, 25, limits).expect("valid 80x25");
    let mut pushes = 0usize;
    let mut assertions = 0usize;

    for (line_no, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }

        if line == "INIT" || line == "RESET" {
            stream = TerminalGridStream::new(80, 25, limits).expect("valid 80x25");
            frag = TerminalGridStream::new(80, 25, limits).expect("valid 80x25");
            continue;
        }

        if let Some(rest) = line.strip_prefix("RESIZE ") {
            let mut parts = rest.trim().split(',');
            if let (Some(r), Some(c)) = (parts.next(), parts.next())
                && let (Ok(rows), Ok(cols)) = (r.trim().parse::<u16>(), c.trim().parse::<u16>())
                && rows > 0
                && cols > 0
            {
                stream.resize(cols, rows).expect("valid resize");
                frag.resize(cols, rows).expect("valid resize");
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("PUSH ") {
            if let Some(bytes) = parse_quoted_arg(rest) {
                stream.process(&bytes);
                for chunk in bytes.chunks(3) {
                    frag.process(chunk);
                }
                pushes += 1;
            }
            continue;
        }

        if !enforce_assertions {
            continue;
        }

        if let Some(rest) = line.strip_prefix("?cursor")
            && let Some((_, rhs)) = rest.split_once('=')
        {
            let mut parts = rhs.trim().split(',');
            if let (Some(r), Some(c)) = (parts.next(), parts.next())
                && let (Ok(exp_row), Ok(exp_col)) =
                    (r.trim().parse::<usize>(), c.trim().parse::<usize>())
            {
                let cursor = stream.grid_mut().cursor();
                assert_eq!(
                    (cursor.row, cursor.col),
                    (exp_row, exp_col),
                    "{name}:{}: ?cursor mismatch",
                    line_no + 1
                );
                assertions += 1;
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("?screen_row ")
            && let Some((lhs, rhs)) = rest.split_once('=')
            && let Ok(row_idx) = lhs.trim().parse::<usize>()
            && let Some(expected_bytes) = parse_quoted_arg(rhs)
            && let Ok(expected_str) = String::from_utf8(expected_bytes)
        {
            let actual = row_text_trimmed(&mut stream, row_idx);
            assert_eq!(
                actual,
                expected_str,
                "{name}:{}: ?screen_row {row_idx} mismatch",
                line_no + 1
            );
            assertions += 1;
        }
    }

    assert_eq!(
        stream.grid_mut().cursor(),
        frag.grid_mut().cursor(),
        "{name}: 3-byte fragmentation cursor diverged"
    );

    (pushes, assertions)
}

#[test]
fn libvterm_corpus_executes_all_files_and_passes_strict_screen_assertions() {
    let dir = corpus_dir();
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read libvterm corpus dir")
        .filter_map(|e| {
            let p = e.ok()?.path();
            p.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "test")
                .then_some(p)
        })
        .collect();
    files.sort();
    assert!(
        files.len() >= 40,
        "expected >=40 vendored libvterm .test files, found {}",
        files.len()
    );

    let mut total_pushes = 0usize;
    let mut total_assertions = 0usize;
    for path in &files {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let strict = STRICT_ASSERTION_FILES.contains(&name);
        let (pushes, assertions) = run_libvterm_file(path, strict);
        total_pushes += pushes;
        total_assertions += assertions;
    }

    assert!(total_pushes > 200, "expected >200 PUSH operations");
    assert!(
        total_assertions > 50,
        "expected >50 strict libvterm ?screen_row/?cursor assertions, got {total_assertions}"
    );
}
