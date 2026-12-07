use bmux_terminal_grid::{Color, GridLimits, Style, StylePalette, TerminalGridStream};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::hint::black_box;

fn styles(n: usize) -> Vec<Style> {
    (0..n)
        .map(|i| Style {
            fg: Some(Color::Rgb {
                r: 0,
                g: i.to_be_bytes()[size_of::<usize>() - 2],
                b: i.to_be_bytes()[size_of::<usize>() - 1],
            }),
            ..Style::default()
        })
        .collect()
}

/// A fixed pseudo-random sequence (64-bit LCG), so fixtures never change between legs.
struct Lcg(u64);

impl Lcg {
    const fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 24
    }

    const fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

/// Styles using both colors and the attribute flags, as a themed TUI or a true-color stream do.
fn mixed(n: usize, seed: u64) -> Vec<Style> {
    let mut lcg = Lcg(seed);
    (0..n)
        .map(|_| {
            let flags = lcg.next();
            let color = |lcg: &mut Lcg| match lcg.next() % 8 {
                0 => None,
                1 | 2 => Some(Color::Indexed(lcg.byte())),
                _ => Some(Color::Rgb {
                    r: lcg.byte(),
                    g: lcg.byte(),
                    b: lcg.byte(),
                }),
            };
            Style {
                fg: color(&mut lcg),
                bg: color(&mut lcg),
                bold: flags & 1 != 0,
                italic: flags & 6 == 6,
                underline: flags & 24 == 24,
                inverse: flags & 96 == 96,
                dim: flags & 384 == 384,
                strike: flags & 1536 == 1536,
                hidden: flags & 6144 == 6144,
                ..Style::default()
            }
        })
        .collect()
}

/// One palette workload: `calls` interns cycling through `keys`, into a fresh palette or into
/// a clone of `base` (built, and its index warmed, outside the measurement).
pub(super) struct Workload {
    keys: Vec<Style>,
    calls: usize,
    base: Option<StylePalette>,
}

pub(super) fn batch(workload: &Workload) {
    let mut palette = workload.base.clone().unwrap_or_default();
    for style in workload.keys.iter().cycle().take(workload.calls) {
        black_box(palette.intern(*black_box(style)));
    }
    black_box(palette);
}

/// Every id `batch` returns, for comparing legs.
pub(super) fn ids(workload: &Workload) -> Vec<u32> {
    let mut palette = workload.base.clone().unwrap_or_default();
    let ids = workload
        .keys
        .iter()
        .cycle()
        .take(workload.calls)
        .map(|style| palette.intern(*style).0)
        .collect();
    assert_eq!(palette.styles().len(), palette.len());
    ids
}

fn hits(keys: Vec<Style>) -> Workload {
    Workload {
        keys,
        calls: 4096,
        base: None,
    }
}

fn misses(keys: Vec<Style>) -> Workload {
    Workload {
        calls: keys.len(),
        keys,
        base: None,
    }
}

/// A warmed palette holding `held`, then `keys` interned into a clone of it.
fn cloned(held: &[Style], keys: Vec<Style>, calls: usize) -> Workload {
    let mut base = StylePalette::default();
    for style in held {
        let _ = base.intern(*style);
    }
    Workload {
        keys,
        calls,
        base: Some(base),
    }
}

pub(super) fn fixture(name: &str) -> Workload {
    match name {
        // Frozen workloads (unchanged since the first experiment).
        "tiny" => hits(styles(4)),
        "indexed" => hits(styles(64)),
        "churn" => misses(styles(4096)),
        "repeat" => hits(styles(1)),
        "conflict" => {
            let mut keys = styles(8192);
            for key in &mut keys {
                if let Some(Color::Rgb { r, g, b }) = &mut key.fg {
                    (*r, *g, *b) = (*g, *b, 0);
                }
            }
            keys.extend_from_within(..);
            keys[8192..].reverse();
            misses(keys)
        }
        // Process and palette construction only: the floor under every other workload.
        "none" => misses(Vec::new()),
        // A themed screen: a couple dozen styles with both colors and flags, alternating.
        "theme" => hits(mixed(24, 1)),
        // A large themed palette alternating among 512 mixed styles.
        "wide" => hits(mixed(512, 2)),
        // High-cardinality true color with both colors and flags: mostly new, then revisited.
        "truecolor" => {
            let mut keys = mixed(4096, 3);
            keys.extend_from_within(..2048);
            misses(keys)
        }
        // First lookups after a clone, all hits: the shared index is only read.
        "clone-hit" => {
            let held = mixed(1024, 4);
            let keys = held.iter().step_by(16).copied().collect();
            cloned(&held, keys, 64)
        }
        // Insertion after a clone: the first new style copies the shared styles and index.
        "clone-insert" => {
            let held = mixed(1024, 5);
            let mut keys: Vec<Style> = held.iter().step_by(32).copied().collect();
            keys.extend(mixed(32, 6));
            cloned(&held, keys, 64)
        }
        // A deserialized palette (duplicates included) whose index is built on first intern.
        "rebuild" => {
            let mut held = mixed(1024, 7);
            held.extend_from_within(256..512);
            held.insert(0, Style::default());
            let keys: Vec<Style> = held.iter().step_by(8).copied().collect();
            Workload {
                calls: keys.len(),
                keys,
                base: Some(StylePalette::from_styles(held)),
            }
        }
        _ => panic!("unknown palette workload"),
    }
}

/// Terminal output replayed through a full grid: what the palette sees in production.
pub(super) struct Replay {
    pub(super) frames: Vec<Vec<u8>>,
}

fn sgr_color(out: &mut String, base: u8, color: Option<Color>) {
    match color {
        None => {
            let _ = write!(out, ";{base}9");
        }
        Some(Color::Indexed(index)) => {
            let _ = write!(out, ";{base}8;5;{index}");
        }
        Some(Color::Rgb { r, g, b }) => {
            let _ = write!(out, ";{base}8;2;{r};{g};{b}");
        }
    }
}

fn sgr(out: &mut String, style: &Style) {
    out.push_str("\x1b[0");
    sgr_color(out, 3, style.fg);
    sgr_color(out, 4, style.bg);
    for (on, code) in [
        (style.bold, 1),
        (style.dim, 2),
        (style.italic, 3),
        (style.underline, 4),
        (style.inverse, 7),
        (style.hidden, 8),
        (style.strike, 9),
    ] {
        if on {
            let _ = write!(out, ";{code}");
        }
    }
    out.push('m');
}

const COLS: u16 = 120;
const ROWS: u16 = 40;

fn pick(lcg: &mut Lcg, len: usize) -> usize {
    usize::try_from(lcg.next()).unwrap() % len
}

pub(super) fn replay(name: &str) -> Replay {
    let frames = match name {
        // Colored logs: a handful of indexed colors, scrolling.
        "logs" => {
            let palette: Vec<Style> = (0..6)
                .map(|i| Style {
                    fg: Some(Color::Indexed(i + 1)),
                    bold: i == 0,
                    ..Style::default()
                })
                .collect();
            let mut lcg = Lcg(11);
            (0..256)
                .map(|frame| {
                    let mut out = String::new();
                    for line in 0..8 {
                        for word in 0..10 {
                            sgr(&mut out, &palette[pick(&mut lcg, palette.len())]);
                            let _ = write!(out, "f{frame}l{line}w{word} ");
                        }
                        out.push_str("\x1b[0m\r\n");
                    }
                    out.into_bytes()
                })
                .collect()
        }
        // A themed editor repainted at random positions: a few dozen mixed styles.
        "editor" => {
            let theme = mixed(40, 12);
            let mut lcg = Lcg(13);
            (0..256)
                .map(|_| {
                    let mut out = String::new();
                    for _ in 0..200 {
                        let row = pick(&mut lcg, usize::from(ROWS)) + 1;
                        let col = pick(&mut lcg, usize::from(COLS - 12)) + 1;
                        let _ = write!(out, "\x1b[{row};{col}H");
                        sgr(&mut out, &theme[pick(&mut lcg, theme.len())]);
                        out.push_str("token_ab");
                    }
                    out.into_bytes()
                })
                .collect()
        }
        // A full-screen true-color animation: every cell a new background each frame.
        "gradient" => (0..32u32)
            .map(|frame| {
                let mut out = String::from("\x1b[H");
                for row in 0..u32::from(ROWS) {
                    for col in 0..u32::from(COLS) {
                        let (r, g, b) = (
                            (col * 2 + frame * 7) % 256,
                            (row * 6 + frame * 3) % 256,
                            (col + row + frame * 5) % 256,
                        );
                        let _ = write!(out, "\x1b[48;2;{r};{g};{b}m ");
                    }
                }
                out.into_bytes()
            })
            .collect(),
        _ => panic!("unknown replay workload"),
    };
    Replay { frames }
}

/// Replay every frame into a fresh grid, returning it.
pub(super) fn replay_once(replay: &Replay) -> TerminalGridStream {
    let mut stream = TerminalGridStream::new(
        COLS,
        ROWS,
        GridLimits {
            scrollback_rows: 64,
        },
    )
    .unwrap();
    for frame in &replay.frames {
        stream.process(black_box(frame));
    }
    stream
}

/// A digest of the final snapshot, palette included, so legs can be compared for identical
/// output.
pub(super) fn replay_digest(replay: &Replay) -> u64 {
    let stream = replay_once(replay);
    let wire = serde_json::to_vec(&stream.snapshot(0, usize::from(ROWS))).unwrap();
    // `DefaultHasher::new` uses fixed keys: the digest is the same in every process.
    let mut hasher = std::hash::DefaultHasher::new();
    wire.hash(&mut hasher);
    hasher.finish()
}
