//! Alacritty's reference tests (`alacritty_terminal/tests/ref/<case>/`): a recorded PTY
//! session, the terminal size and scrollback it ran with, and the grid Alacritty ended with.
//!
//! Each case directory replays `alacritty.recording` and compares every row of the final grid
//! (screen and scrollback) with `grid.json.gz`: cell text (with zero-width marks), width, and
//! style (colours and flags mapped onto the grid's `Style`). Underline kinds, underline
//! colours and hyperlinks have no grid counterpart and are counted as unchecked.

use crate::corpus::{Adapter, Corpus, Loader};
use crate::model::{
    Assertion, Case, CellExpect, ColorExpect, Expect, Glyph, RowRef, Size, Step, StyleExpect,
    Unsupported,
};
use bmux_terminal_grid::Color;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::path::Path;

pub const ADAPTER: Adapter = Adapter {
    unsupported: UNSUPPORTED,
    load,
};

const RECORDING: &str = "alacritty.recording";
const SIZE: &str = "size.json";
const CONFIG: &str = "config.json";
const GRID: &str = "grid.json.gz";
/// Largest decompressed `grid.json` accepted (upstream's largest is about 19 MB).
const GRID_LIMIT_BYTES: usize = 64 << 20;

const UNDERLINE_KIND: &str = "underline kind";
const UNDERLINE_COLOUR: &str = "underline colour";
const HYPERLINK: &str = "hyperlink";
const TAB_CELL: &str = "tab cell";

const UNSUPPORTED: &[Unsupported] = &[
    Unsupported {
        directives: &[UNDERLINE_KIND],
        reason: "the grid keeps underline as one flag: double, curly, dotted and dashed are checked as underlined",
    },
    Unsupported {
        directives: &[UNDERLINE_COLOUR],
        reason: "the grid does not store underline colour (SGR 58)",
    },
    Unsupported {
        directives: &[HYPERLINK],
        reason: "the grid does not attach OSC 8 hyperlinks to cells",
    },
    Unsupported {
        directives: &[TAB_CELL],
        reason: "Alacritty keeps a tab character in the cell a tab started from, so copying keeps \
                 the tab; it shows as a blank, which is what the grid holds and what is checked",
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TermSize {
    columns: u16,
    screen_lines: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    history_size: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grid {
    raw: Storage,
    columns: usize,
    lines: usize,
    display_offset: usize,
    max_scroll_limit: usize,
}

/// Alacritty's ring buffer of rows: index `zero` is the bottom screen row, and indices grow
/// upwards through the screen into scrollback.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Storage {
    inner: Vec<Row>,
    zero: usize,
    /// Serialized by this Alacritty version as the last screen line's index; unused.
    #[serde(rename = "visible_lines")]
    _visible_lines: IgnoredAny,
    len: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    inner: Vec<Cell>,
    /// Alacritty's occupancy hint for rendering; unused.
    #[serde(rename = "occ")]
    _occ: IgnoredAny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cell {
    c: char,
    fg: AlacrittyColor,
    bg: AlacrittyColor,
    /// `bitflags` names joined with ` | `.
    flags: String,
    extra: Option<Extra>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Extra {
    zerowidth: Vec<char>,
    underline_color: Option<AlacrittyColor>,
    hyperlink: Option<serde_json::Value>,
}

#[derive(Deserialize)]
enum AlacrittyColor {
    Named(String),
    Spec { r: u8, g: u8, b: u8 },
    Indexed(u8),
}

/// Alacritty's named colours that are palette entries, in palette order.
const NAMED_PALETTE: [&str; 16] = [
    "Black",
    "Red",
    "Green",
    "Yellow",
    "Blue",
    "Magenta",
    "Cyan",
    "White",
    "BrightBlack",
    "BrightRed",
    "BrightGreen",
    "BrightYellow",
    "BrightBlue",
    "BrightMagenta",
    "BrightCyan",
    "BrightWhite",
];

fn load(corpus: &Corpus, loader: &mut Loader) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(&corpus.dir)
        .map_err(|err| err.to_string())?
        .filter_map(|entry| Some(entry.ok()?.path()).filter(|path| path.is_dir()))
        .collect();
    dirs.sort();
    for dir in dirs {
        let case = load_case(&dir, loader).map_err(|err| format!("{}: {err}", dir.display()))?;
        cases.push(case);
    }
    Ok(cases)
}

fn json<T: for<'de> Deserialize<'de>>(bytes: &[u8], name: &str) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|err| format!("{name}: {err}"))
}

fn load_case(dir: &Path, loader: &mut Loader) -> Result<Case, String> {
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("unnamed case")?
        .to_owned();
    let size: TermSize = json(&loader.read(&dir.join(SIZE))?, SIZE)?;
    let config: Config = json(&loader.read(&dir.join(CONFIG))?, CONFIG)?;
    let recording = loader.read(&dir.join(RECORDING))?;
    let compressed = loader.read(&dir.join(GRID))?;
    let grid_json =
        switchy_deflate::decompress(switchy_deflate::Format::Gzip, &compressed, GRID_LIMIT_BYTES)
            .map_err(|err| format!("{GRID}: {err:?}"))?;
    let grid: Grid = json(&grid_json, GRID)?;

    let lines = usize::from(size.screen_lines);
    if (grid.columns, grid.lines) != (usize::from(size.columns), lines)
        || grid.display_offset != 0
        || grid.max_scroll_limit != config.history_size
        || grid.raw.len != grid.raw.inner.len()
        || grid.raw.len < lines
    {
        return Err(format!(
            "{GRID} does not describe a {}x{lines} grid scrolled to the bottom with {} rows of scrollback",
            size.columns, config.history_size
        ));
    }

    let mut steps = vec![Step::Feed(recording)];
    let ring = |offset: usize| &grid.raw.inner[(grid.raw.zero + offset) % grid.raw.len];
    for line in 0..lines {
        steps.push(row_step(
            format!("screen {line}"),
            RowRef::Screen(line),
            ring(lines - 1 - line),
            loader,
        )?);
    }
    for up in 1..=grid.raw.len - lines {
        steps.push(row_step(
            format!("history {up}"),
            RowRef::History(up),
            ring(lines - 1 + up),
            loader,
        )?);
    }
    Ok(Case {
        id,
        size: Size {
            cols: size.columns,
            rows: size.screen_lines,
        },
        scrollback: config.history_size,
        steps,
    })
}

fn row_step(label: String, row: RowRef, source: &Row, loader: &mut Loader) -> Result<Step, String> {
    let mut wrapped = false;
    let mut cells = Vec::with_capacity(source.inner.len());
    for cell in &source.inner {
        let mut expect = CellExpect {
            style: StyleExpect {
                fg: Some(ColorExpect::Exact(color(&cell.fg, "Foreground")?)),
                bg: Some(ColorExpect::Exact(color(&cell.bg, "Background")?)),
                bold: Some(false),
                dim: Some(false),
                italic: Some(false),
                underline: Some(false),
                inverse: Some(false),
                strike: Some(false),
                hidden: Some(false),
            },
            ..CellExpect::default()
        };
        let mut width = 1;
        let mut spacer = false;
        for flag in cell.flags.split(" | ").filter(|flag| !flag.is_empty()) {
            let style = &mut expect.style;
            match flag {
                "BOLD" => style.bold = Some(true),
                "DIM" => style.dim = Some(true),
                "ITALIC" => style.italic = Some(true),
                "INVERSE" => style.inverse = Some(true),
                "HIDDEN" => style.hidden = Some(true),
                "STRIKEOUT" => style.strike = Some(true),
                "UNDERLINE" => style.underline = Some(true),
                "DOUBLE_UNDERLINE" | "UNDERCURL" | "DOTTED_UNDERLINE" | "DASHED_UNDERLINE" => {
                    style.underline = Some(true);
                    loader.skip(UNDERLINE_KIND)?;
                }
                "WRAPLINE" => wrapped = true,
                "WIDE_CHAR" => width = 2,
                "WIDE_CHAR_SPACER" => spacer = true,
                other => return Err(format!("{label}: unknown cell flag {other:?}")),
            }
        }
        let mut text = if cell.c == '\t' {
            loader.skip(TAB_CELL)?;
            " ".to_owned()
        } else {
            cell.c.to_string()
        };
        if let Some(extra) = &cell.extra {
            text.extend(&extra.zerowidth);
            if extra.underline_color.is_some() {
                loader.skip(UNDERLINE_COLOUR)?;
            }
            if extra.hyperlink.is_some() {
                loader.skip(HYPERLINK)?;
            }
        }
        if spacer {
            expect.glyph = Some(Glyph::WideSpacer);
        } else {
            expect.glyph = Some(Glyph::Text(text));
            expect.width = Some(width);
        }
        cells.push(expect);
    }
    Ok(Step::Expect(Expect {
        context: format!("{label} of the final grid"),
        label,
        assertion: Assertion::Row {
            row,
            cells,
            wrapped,
        },
    }))
}

/// The grid colour for an Alacritty colour; `default` is the named colour meaning the
/// terminal default for this layer.
fn color(color: &AlacrittyColor, default: &str) -> Result<Option<Color>, String> {
    Ok(match color {
        AlacrittyColor::Named(name) if name == default => None,
        AlacrittyColor::Named(name) => {
            let index = NAMED_PALETTE
                .iter()
                .position(|named| named == name)
                .ok_or_else(|| format!("unknown named colour {name:?}"))?;
            Some(Color::Indexed(
                u8::try_from(index).map_err(|err| err.to_string())?,
            ))
        }
        AlacrittyColor::Spec { r, g, b } => Some(Color::Rgb {
            r: *r,
            g: *g,
            b: *b,
        }),
        AlacrittyColor::Indexed(index) => Some(Color::Indexed(*index)),
    })
}
