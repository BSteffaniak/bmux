//! Golden parser traces written for bmux: `<name>.trace` files, each holding its input and
//! the full rendering (`golden.rs`) of the terminal it leaves.
//!
//! ```text
//! # What the trace pins down (comment lines are kept).
//! size 12x1          (columns x rows, once, first)
//! scrollback 5       (rows of scrollback, once, first)
//! feed \e]0;title\a  (output, in `escapes.rs` notation; one chunk per line)
//! resize 6x4         (columns x rows)
//! === rendered (BMUX_BLESS=1 regenerates) ===
//! state
//!   ...
//! ```
//!
//! A new trace needs only its input: `BMUX_BLESS=1` writes the rendering.

use crate::corpus::{Adapter, Corpus, Loader};
use crate::escapes;
use crate::model::{Case, Golden, Size, Step};

pub const ADAPTER: Adapter = Adapter {
    unsupported: &[],
    load,
};

const EXTENSION: &str = "trace";
const SEPARATOR: &str = "=== rendered (BMUX_BLESS=1 regenerates) ===";

fn load(corpus: &Corpus, loader: &mut Loader) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    for path in crate::corpus::files_under(&corpus.dir)? {
        if path
            .extension()
            .is_none_or(|extension| extension != EXTENSION)
        {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| format!("{}: unnamed trace", path.display()))?
            .to_owned();
        let text = loader.read_text(&path)?;
        let (input, expected) = match text.split_once(&format!("{SEPARATOR}\n")) {
            Some((input, expected)) => (input, expected),
            None => (text.as_str(), ""),
        };
        let preamble = format!("{input}{SEPARATOR}\n");
        let mut case =
            parse_input(&id, input).map_err(|err| format!("{}: {err}", path.display()))?;
        case.steps.push(Step::Golden(Golden {
            file: path,
            preamble,
            expected: expected.to_owned(),
        }));
        cases.push(case);
    }
    Ok(cases)
}

fn parse_input(id: &str, input: &str) -> Result<Case, String> {
    let mut size = None;
    let mut scrollback = None;
    let mut steps = Vec::new();
    for (index, line) in input.lines().enumerate() {
        let line_no = index + 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (directive, argument) = line.split_once(' ').unwrap_or((line, ""));
        let setup_done = size.is_some() && scrollback.is_some();
        match directive {
            "size" if steps.is_empty() && size.is_none() => size = Some(parse_size(argument)?),
            "scrollback" if steps.is_empty() && scrollback.is_none() => {
                scrollback = Some(
                    argument
                        .parse()
                        .map_err(|err| format!("line {line_no}: {err}"))?,
                );
            }
            "feed" if setup_done => steps.push(Step::Feed(escapes::decode(argument)?)),
            "resize" if setup_done => steps.push(Step::Resize(parse_size(argument)?)),
            _ => return Err(format!("line {line_no}: unexpected {line:?}")),
        }
    }
    Ok(Case {
        id: id.to_owned(),
        size: size.ok_or("no size")?,
        scrollback: scrollback.ok_or("no scrollback")?,
        steps,
    })
}

fn parse_size(text: &str) -> Result<Size, String> {
    let (cols, rows) = text
        .split_once('x')
        .ok_or_else(|| format!("size {text:?} is not COLSxROWS"))?;
    let parse = |n: &str| {
        n.parse::<u16>()
            .map_err(|err| format!("size {text:?}: {err}"))
    };
    Ok(Size {
        cols: parse(cols)?,
        rows: parse(rows)?,
    })
}
