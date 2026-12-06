//! libvterm's test scripts (`t/*.test`), read with the semantics of its harness
//! (`t/run-test.pl` and `t/harness.c` at the vendored revision).
//!
//! Each file is one case on an 80x25 terminal. Commands (`PUSH`, `RESET`, `RESIZE`, ...)
//! become steps; `?` queries of state the grid exposes become assertions; callback
//! expectations (lower-case lines: `putglyph`, `erase`, ...) and harness configuration are
//! declared unsupported. `$SEQ lo hi: line` repeats `line` with `\#` replaced by each value
//! and `$REP n: line` repeats it `n` times, as the harness does.

use crate::corpus::{Adapter, Corpus, Loader};
use crate::escapes;
use crate::model::{
    Assertion, Case, CellExpect, ColorExpect, Expect, Glyph, Palette, Region, Size, Step,
    StyleExpect, Unsupported,
};
use bmux_terminal_grid::Color;

pub const ADAPTER: Adapter = Adapter {
    unsupported: UNSUPPORTED,
    load,
};

/// `vterm_new(25, 80)` in the harness.
const SIZE: Size = Size { cols: 80, rows: 25 };
/// The harness keeps no scrollback: pushed rows are only printed (`WANTSCREEN b`), and rows
/// pulled back on resize are fabricated.
const SCROLLBACK: usize = 0;
const EXTENSION: &str = "test";

/// Callback expectations, harness switches and queries the grid has nothing to compare with.
const UNSUPPORTED: &[Unsupported] = &[
    Unsupported {
        directives: &[
            "putglyph",
            "movecursor",
            "scrollrect",
            "moverect",
            "premove",
            "erase",
            "settermprop",
            "damage",
            "sb_pushline",
            "sb_popline",
            "sb_clear",
            "selection-set",
            "selection-query",
        ],
        reason: "libvterm callback event; the grid exposes resulting state, which the ? queries check",
    },
    Unsupported {
        directives: &[
            "text", "control", "escape", "csi", "osc", "dcs", "apc", "pm", "sos",
        ],
        reason: "parser callback event (WANTPARSER); the grid exposes no parser events",
    },
    Unsupported {
        directives: &["output"],
        reason: "terminal replies (DA, DSR, DECRQSS, ...): the grid writes none, bmux answers queries elsewhere",
    },
    Unsupported {
        directives: &["encout", "ENCIN"],
        reason: "libvterm's character-set encoder (WANTENCODING), which bmux does not have",
    },
    Unsupported {
        directives: &["WANTSTATE", "WANTPARSER", "WANTENCODING"],
        reason: "selects which libvterm callbacks the harness prints; the grid has no such switch",
    },
    Unsupported {
        directives: &["WANTSCREEN"],
        reason: "selects libvterm screen callbacks and features; the grid always has the alternate screen, scrollback and reflow",
    },
    Unsupported {
        directives: &["UTF8 0"],
        reason: "non-UTF-8 input mode; bmux always decodes UTF-8",
    },
    Unsupported {
        directives: &[
            "INKEY",
            "INCHAR",
            "MOUSEMOVE",
            "MOUSEBTN",
            "PASTE",
            "FOCUS",
            "SELECTION",
        ],
        reason: "keyboard, mouse, paste, focus or selection input encoding, which lives outside the grid",
    },
    Unsupported {
        directives: &["DAMAGEMERGE", "DAMAGEFLUSH"],
        reason: "damage-callback batching; the grid reports no damage events",
    },
    Unsupported {
        directives: &["SETDEFAULTCOL"],
        reason: "sets libvterm's RGB default colours; bmux keeps default colours symbolic",
    },
    Unsupported {
        directives: &["?pen blink", "?screen_cell attr K"],
        reason: "the grid has no blink attribute",
    },
    Unsupported {
        directives: &["?pen font", "?screen_cell attr F"],
        reason: "the grid has no alternate fonts (SGR 10-19)",
    },
    Unsupported {
        directives: &[
            "?pen small",
            "?pen baseline",
            "?screen_cell attr S",
            "?screen_cell attr ^",
            "?screen_cell attr _",
        ],
        reason: "the grid has no small or sub/superscript attributes",
    },
    Unsupported {
        directives: &[
            "?screen_cell dwl",
            "?lineinfo dwl",
            "?screen_cell dhl",
            "?lineinfo dhl",
        ],
        reason: "the grid has no double-width or double-height lines (DECDWL, DECDHL)",
    },
    Unsupported {
        directives: &["?screen_attrs_extent"],
        reason: "the grid exposes no attribute-extent query",
    },
];

/// libvterm's built-in palette (`src/pen.c`) and default colours, which `?screen_cell` reports
/// every colour through.
static PALETTE: Palette = Palette {
    default_fg: (240, 240, 240),
    default_bg: (0, 0, 0),
    resolve_indexed,
};

fn resolve_indexed(index: u8) -> (u8, u8, u8) {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (224, 0, 0),
        (0, 224, 0),
        (224, 224, 0),
        (0, 0, 224),
        (224, 0, 224),
        (0, 224, 224),
        (224, 224, 224),
        (128, 128, 128),
        (255, 64, 64),
        (64, 255, 64),
        (255, 255, 64),
        (64, 64, 255),
        (255, 64, 255),
        (64, 255, 255),
        (255, 255, 255),
    ];
    const CUBE_SIDE: usize = 6;
    const RAMP6: [u8; CUBE_SIDE] = [0x00, 0x33, 0x66, 0x99, 0xCC, 0xFF];
    const RAMP24: [u8; 24] = [
        0x00, 0x0B, 0x16, 0x21, 0x2C, 0x37, 0x42, 0x4D, 0x58, 0x63, 0x6E, 0x79, 0x85, 0x90, 0x9B,
        0xA6, 0xB1, 0xBC, 0xC7, 0xD2, 0xDD, 0xE8, 0xF3, 0xFF,
    ];
    const CUBE_START: u8 = 16;
    const GREYS_START: u8 = 232;
    match index {
        0..CUBE_START => ANSI[usize::from(index)],
        CUBE_START..GREYS_START => {
            let cube = usize::from(index - CUBE_START);
            (
                RAMP6[cube / (CUBE_SIDE * CUBE_SIDE)],
                RAMP6[cube / CUBE_SIDE % CUBE_SIDE],
                RAMP6[cube % CUBE_SIDE],
            )
        }
        GREYS_START.. => {
            let grey = RAMP24[usize::from(index - GREYS_START)];
            (grey, grey, grey)
        }
    }
}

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
            .ok_or_else(|| format!("{}: unnamed test", path.display()))?
            .to_owned();
        let text = loader.read_text(&path)?;
        let mut script = Script {
            loader,
            steps: Vec::new(),
            heading: String::new(),
        };
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_start();
            if line == "__END__" {
                break;
            }
            script
                .line(line, &format!("L{}", index + 1))
                .map_err(|err| format!("{}:{}: {err}", path.display(), index + 1))?;
        }
        cases.push(Case {
            id,
            size: SIZE,
            scrollback: SCROLLBACK,
            steps: script.steps,
        });
    }
    Ok(cases)
}

struct Script<'a> {
    loader: &'a mut Loader,
    steps: Vec<Step>,
    /// The latest `!` heading, naming the part of the test that follows.
    heading: String,
}

impl Script<'_> {
    fn line(&mut self, line: &str, label: &str) -> Result<(), String> {
        if line.is_empty() || line.starts_with('#') {
            return Ok(());
        }
        if let Some(heading) = line.strip_prefix('!') {
            heading.clone_into(&mut self.heading);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("$SEQ") {
            let (range, body) = rest.split_once(':').ok_or("$SEQ without ':'")?;
            let mut bounds = range.split_whitespace().map(str::parse::<u32>);
            let (Some(Ok(low)), Some(Ok(high)), None) =
                (bounds.next(), bounds.next(), bounds.next())
            else {
                return Err(format!("bad $SEQ range {range:?}"));
            };
            for value in low..=high {
                let body = body.trim_start().replace("\\#", &value.to_string());
                self.line(&body, &format!("{label}#{value}"))?;
            }
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("$REP") {
            let (count, body) = rest.split_once(':').ok_or("$REP without ':'")?;
            let count: u32 = count
                .trim()
                .parse()
                .map_err(|err| format!("bad $REP count: {err}"))?;
            for repetition in 1..=count {
                self.line(body.trim_start(), &format!("{label}#{repetition}"))?;
            }
            return Ok(());
        }
        if let Some(query) = line.strip_prefix('?') {
            return self.query(query, label);
        }
        let word = line.split_whitespace().next().unwrap_or_default();
        if word.starts_with(|c: char| c.is_ascii_lowercase()) {
            return self.loader.skip(word);
        }
        self.command(line, word)
    }

    fn command(&mut self, line: &str, word: &str) -> Result<(), String> {
        let argument = line[word.len()..].trim();
        match word {
            // The harness creates the terminal once; later INITs only re-attach output.
            "INIT" => {}
            "UTF8" if argument == "1" => {}
            "UTF8" if argument == "0" => self.loader.skip("UTF8 0")?,
            "RESET" => self.steps.push(Step::Reset),
            "RESIZE" => {
                let [rows, cols] = numbers(argument)?;
                self.steps.push(Step::Resize(Size {
                    cols: u16::try_from(cols).map_err(|err| err.to_string())?,
                    rows: u16::try_from(rows).map_err(|err| err.to_string())?,
                }));
            }
            "PUSH" => self.steps.push(Step::Feed(perl_string(argument)?)),
            _ => self.loader.skip(word)?,
        }
        Ok(())
    }

    fn query(&mut self, query: &str, label: &str) -> Result<(), String> {
        let (subject, expected) = query
            .split_once('=')
            .ok_or_else(|| format!("query without '=': ?{query}"))?;
        let expected = expected.trim();
        let mut words = subject.split_whitespace();
        let name = words.next().unwrap_or_default();
        let argument = words.collect::<Vec<_>>().join(" ");
        let assertion = match name {
            "cursor" => {
                let [row, col] = numbers(expected)?;
                Assertion::Cursor { row, col }
            }
            "screen_row" => {
                let row = argument
                    .parse()
                    .map_err(|err| format!("?screen_row row: {err}"))?;
                Assertion::Text {
                    region: Region {
                        top: row,
                        bottom: row + 1,
                        left: 0,
                        right: None,
                    },
                    text: chars_value(expected)?,
                }
            }
            "screen_chars" => Assertion::Text {
                region: region(&argument)?,
                text: chars_value(expected)?,
            },
            "screen_text" => Assertion::Text {
                region: region(&argument)?,
                text: utf8_value(expected)?,
            },
            "screen_cell" => {
                let [row, col] = numbers(&argument)?;
                Assertion::Cell {
                    row,
                    col,
                    cell: self.screen_cell(expected)?,
                }
            }
            "screen_eol" => {
                let [row, col] = numbers(&argument)?;
                Assertion::EndOfLine {
                    row,
                    col,
                    blank: flag(expected)?,
                }
            }
            "lineinfo" => {
                let row = argument
                    .parse()
                    .map_err(|err| format!("?lineinfo row: {err}"))?;
                let mut continues = false;
                for info in expected.split_whitespace() {
                    match info {
                        "cont" => continues = true,
                        "dwl" | "dhl" => self.loader.skip(&format!("?lineinfo {info}"))?,
                        other => return Err(format!("unknown line info {other:?}")),
                    }
                }
                Assertion::Continuation { row, continues }
            }
            "pen" => match self.pen(&argument, expected)? {
                Some(style) => Assertion::Pen(style),
                None => return Ok(()),
            },
            "screen_attrs_extent" => return self.loader.skip("?screen_attrs_extent"),
            other => return Err(format!("unknown query ?{other}")),
        };
        self.steps.push(Step::Expect(Expect {
            label: label.to_owned(),
            context: format!("?{query} under {:?}", self.heading),
            assertion,
        }));
        Ok(())
    }

    /// `?pen ATTRIBUTE = VALUE`, or `None` for an attribute the grid does not have.
    fn pen(&mut self, attribute: &str, value: &str) -> Result<Option<StyleExpect>, String> {
        let mut style = StyleExpect::default();
        match attribute {
            "bold" => style.bold = Some(on_off(value)?),
            "italic" => style.italic = Some(on_off(value)?),
            "reverse" => style.inverse = Some(on_off(value)?),
            // libvterm counts underline kinds (1 single, 2 double, 3 curly); the grid keeps one flag.
            "underline" => {
                style.underline = Some(value.parse::<u8>().map_err(|err| err.to_string())? != 0)
            }
            "foreground" => style.fg = Some(ColorExpect::Exact(pen_color(value)?)),
            "background" => style.bg = Some(ColorExpect::Exact(pen_color(value)?)),
            "blink" | "font" | "small" | "baseline" => {
                self.loader.skip(&format!("?pen {attribute}"))?;
                return Ok(None);
            }
            other => return Err(format!("unknown pen attribute {other:?}")),
        }
        Ok(Some(style))
    }

    /// `{0x41,...} width=1 attrs={BU1} [dwl] [dhl-top] fg=rgb(..) bg=rgb(..)`.
    fn screen_cell(&mut self, value: &str) -> Result<CellExpect, String> {
        let (chars, fields) = value
            .strip_prefix('{')
            .and_then(|rest| rest.split_once('}'))
            .ok_or_else(|| format!("bad cell {value:?}"))?;
        let text = chars_value(chars)?;
        let mut cell = CellExpect {
            // An erased libvterm cell has no characters; a grid blank holds a space.
            glyph: Some(Glyph::Text(if text.is_empty() {
                " ".to_owned()
            } else {
                text
            })),
            ..CellExpect::default()
        };
        let mut style = StyleExpect {
            bold: Some(false),
            italic: Some(false),
            underline: Some(false),
            inverse: Some(false),
            ..StyleExpect::default()
        };
        for field in fields.split_whitespace() {
            if let Some(width) = field.strip_prefix("width=") {
                cell.width = Some(width.parse().map_err(|err| format!("width: {err}"))?);
            } else if let Some(attrs) = field
                .strip_prefix("attrs={")
                .and_then(|a| a.strip_suffix('}'))
            {
                for attr in attrs.chars().filter(|c| !c.is_ascii_digit()) {
                    match attr {
                        'B' => style.bold = Some(true),
                        'I' => style.italic = Some(true),
                        'U' => style.underline = Some(true),
                        'R' => style.inverse = Some(true),
                        'K' | 'F' | 'S' | '^' | '_' => {
                            self.loader.skip(&format!("?screen_cell attr {attr}"))?
                        }
                        other => return Err(format!("unknown cell attribute {other:?}")),
                    }
                }
            } else if let Some(rgb) = field.strip_prefix("fg=") {
                style.fg = Some(ColorExpect::Resolved {
                    rgb: rgb_triple(rgb)?,
                    palette: &PALETTE,
                });
            } else if let Some(rgb) = field.strip_prefix("bg=") {
                style.bg = Some(ColorExpect::Resolved {
                    rgb: rgb_triple(rgb)?,
                    palette: &PALETTE,
                });
            } else if field == "dwl" {
                self.loader.skip("?screen_cell dwl")?;
            } else if field.starts_with("dhl-") {
                self.loader.skip("?screen_cell dhl")?;
            } else {
                return Err(format!("unknown cell field {field:?}"));
            }
        }
        cell.style = style;
        Ok(cell)
    }
}

/// A Perl string expression as the harness `eval`s it for `PUSH`: double-quoted strings,
/// each optionally repeated (`"ab" x 3`), joined with `.`.
fn perl_string(expression: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut rest = expression.trim();
    loop {
        let body = rest
            .strip_prefix('"')
            .ok_or_else(|| format!("expected a string at {rest:?}"))?;
        let mut end = None;
        let mut escaped = false;
        let mut chars = body.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => {
                    end = Some(index);
                    break;
                }
                // `$name`, `@name` and `${...}` would interpolate a Perl variable.
                '$' | '@'
                    if chars.peek().is_some_and(|&(_, next)| {
                        next.is_ascii_alphanumeric() || matches!(next, '_' | '{')
                    }) =>
                {
                    return Err(format!("Perl would interpolate {ch} in {expression:?}"));
                }
                _ => {}
            }
        }
        let end = end.ok_or_else(|| format!("unterminated string in {expression:?}"))?;
        let unit = escapes::decode(&body[..end])?;
        rest = body[end + 1..].trim_start();
        let mut repeat = 1;
        if let Some(count) = rest.strip_prefix('x') {
            let digits = count.trim_start();
            let len = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            repeat = digits[..len]
                .parse()
                .map_err(|err| format!("bad repeat in {expression:?}: {err}"))?;
            rest = digits[len..].trim_start();
        }
        out.extend(unit.repeat(repeat));
        match rest.strip_prefix('.') {
            Some(next) => rest = next.trim_start(),
            None if rest.is_empty() => return Ok(out),
            None => return Err(format!("unexpected {rest:?} in {expression:?}")),
        }
    }
}

/// A character-list value: a Perl string, `0xHH,...` code points, or nothing.
fn chars_value(value: &str) -> Result<String, String> {
    if value.starts_with('"') {
        return String::from_utf8(perl_string(value)?).map_err(|err| err.to_string());
    }
    hex_list(value)?
        .into_iter()
        .map(|code| char::from_u32(code).ok_or_else(|| format!("bad code point {code:#x}")))
        .collect()
}

/// A byte-list value, `0xHH,...` (or nothing), holding UTF-8 text.
fn utf8_value(value: &str) -> Result<String, String> {
    let bytes = hex_list(value)?
        .into_iter()
        .map(|byte| u8::try_from(byte).map_err(|_| format!("{byte:#x} is not a byte")))
        .collect::<Result<Vec<u8>, _>>()?;
    String::from_utf8(bytes).map_err(|err| format!("{value:?}: {err}"))
}

fn hex_list(value: &str) -> Result<Vec<u32>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| {
            let digits = item
                .strip_prefix("0x")
                .ok_or_else(|| format!("{item:?} is not 0x hex"))?;
            u32::from_str_radix(digits, 16).map_err(|err| format!("{item:?}: {err}"))
        })
        .collect()
}

fn numbers<const N: usize>(text: &str) -> Result<[usize; N], String> {
    let parsed: Vec<usize> = text
        .split(',')
        .map(|n| n.trim().parse().map_err(|err| format!("{text:?}: {err}")))
        .collect::<Result<_, _>>()?;
    parsed
        .try_into()
        .map_err(|_| format!("{text:?} is not {N} numbers"))
}

/// `ROW` (that whole row) or `TOP,LEFT,BOTTOM,RIGHT`.
fn region(text: &str) -> Result<Region, String> {
    if let Ok([top, left, bottom, right]) = numbers(text) {
        return Ok(Region {
            top,
            bottom,
            left,
            right: Some(right),
        });
    }
    let [row] = numbers(text)?;
    Ok(Region {
        top: row,
        bottom: row + 1,
        left: 0,
        right: None,
    })
}

fn flag(text: &str) -> Result<bool, String> {
    match text {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(format!("{other:?} is not 0 or 1")),
    }
}

fn on_off(text: &str) -> Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("{other:?} is not on or off")),
    }
}

/// A pen colour as the harness prints it: `idx(N)`, `rgb(R,G,B)`, or either with an
/// `is_default_fg`/`is_default_bg` flag (the terminal default).
fn pen_color(text: &str) -> Result<Option<Color>, String> {
    let inner = |prefix: &str| {
        text.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(')'))
    };
    if let Some(args) = inner("idx(") {
        let mut parts = args.split(',');
        let index = parts
            .next()
            .unwrap_or_default()
            .parse()
            .map_err(|err| format!("{text:?}: {err}"))?;
        return Ok(if parts.next().is_some() {
            None
        } else {
            Some(Color::Indexed(index))
        });
    }
    let args = inner("rgb(").ok_or_else(|| format!("bad colour {text:?}"))?;
    let parts: Vec<&str> = args.split(',').collect();
    match parts.as_slice() {
        [_, _, _, flag] if flag.starts_with("is_default") => Ok(None),
        [r, g, b] => {
            let (r, g, b) = rgb_triple(&format!("rgb({r},{g},{b})"))?;
            Ok(Some(Color::Rgb { r, g, b }))
        }
        _ => Err(format!("bad colour {text:?}")),
    }
}

fn rgb_triple(text: &str) -> Result<(u8, u8, u8), String> {
    let args = text
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or_else(|| format!("bad colour {text:?}"))?;
    let channels: Vec<u8> = args
        .split(',')
        .map(|n| n.trim().parse().map_err(|err| format!("{text:?}: {err}")))
        .collect::<Result<_, _>>()?;
    match channels.as_slice() {
        [r, g, b] => Ok((*r, *g, *b)),
        _ => Err(format!("bad colour {text:?}")),
    }
}
