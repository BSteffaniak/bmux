//! Markus Kuhn's UTF-8 decoder capability and stress test (`UTF-8-test.txt`).
//!
//! The file is fed to a terminal wide and tall enough that no line wraps and nothing scrolls,
//! each line ended with CR LF (a tty's `onlcr`). Every row must then hold its line as Unicode's recommended
//! substitution decodes it: each maximal ill-formed subpart becomes one U+FFFD, which checks
//! that malformed input is shown and that decoding resynchronises right after it; control
//! characters print nothing.
//!
//! Kuhn ended the test lines with `|` so the bars line up (in column 79, though a few lines are
//! shorter) when every character, and every malformed sequence, takes one column. Each bar is
//! checked to sit at its line's character count, for the lines where that design applies to
//! bmux; the rest are counted as unchecked under the rules below.

use crate::corpus::{Adapter, Corpus, Loader};
use crate::model::{Assertion, Case, CellExpect, Expect, Glyph, Region, Size, Step, Unsupported};

pub const ADAPTER: Adapter = Adapter {
    unsupported: UNSUPPORTED,
    load,
};

const FILE: &str = "UTF-8-test.txt";
/// Columns a character can take.
const WIDEST_CHARACTER: usize = 2;
const BAR: char = '|';
const MALFORMED: &str = "bar column: malformed line";
const CONTROL: &str = "bar column: control character";

const UNSUPPORTED: &[Unsupported] = &[
    Unsupported {
        directives: &[MALFORMED],
        reason: "bmux does not replace each malformed sequence with one U+FFFD (Kuhn accepts \
                 that and says to ignore the bar column then); the row's text is still checked",
    },
    Unsupported {
        directives: &[CONTROL],
        reason: "a control character occupies no cell (Kuhn exempts 2.1.1 and 2.2.1; the C1 \
                 control U+0080 in 2.1.2 is the same case); the row's text is still checked",
    },
];

fn load(corpus: &Corpus, loader: &mut Loader) -> Result<Vec<Case>, String> {
    let path = corpus.dir.join(FILE);
    let bytes = loader.read(&path)?;
    let content = bytes
        .strip_suffix(b"\n")
        .ok_or("file does not end with a newline")?;
    let lines: Vec<&[u8]> = content.split(|&byte| byte == b'\n').collect();

    let mut steps = vec![Step::Feed(lines.join(&b"\r\n"[..]))];
    for (row, line) in lines.iter().enumerate() {
        let line_no = row + 1;
        let decoded = String::from_utf8_lossy(line);
        let text: String = decoded.chars().filter(|ch| !ch.is_control()).collect();
        steps.push(Step::Expect(Expect {
            label: format!("L{line_no} text"),
            context: format!("{FILE}:{line_no}"),
            assertion: Assertion::Text {
                region: Region {
                    top: row,
                    bottom: row + 1,
                    left: 0,
                    right: None,
                },
                text: text.trim_end().to_owned(),
            },
        }));
        if !decoded.ends_with(BAR) {
            continue;
        }
        if std::str::from_utf8(line).is_err() {
            loader.skip(MALFORMED)?;
        } else if decoded.chars().any(char::is_control) {
            loader.skip(CONTROL)?;
        } else {
            steps.push(Step::Expect(Expect {
                label: format!("L{line_no} bar"),
                context: format!("{FILE}:{line_no}"),
                assertion: Assertion::Cell {
                    row,
                    col: decoded.chars().count() - 1,
                    cell: CellExpect {
                        glyph: Some(Glyph::Text(BAR.to_string())),
                        ..CellExpect::default()
                    },
                },
            }));
        }
    }
    // Malformed lines decode to more characters than they have columns in Kuhn's layout.
    let longest = lines
        .iter()
        .map(|line| String::from_utf8_lossy(line).chars().count())
        .max()
        .unwrap_or_default();
    let cols = u16::try_from(longest * WIDEST_CHARACTER)
        .map_err(|err| format!("lines too long: {err}"))?;
    let rows = u16::try_from(lines.len() + 1).map_err(|err| format!("too many lines: {err}"))?;
    Ok(vec![Case {
        id: "UTF-8-test".to_owned(),
        size: Size { cols, rows },
        scrollback: 0,
        steps,
    }])
}
