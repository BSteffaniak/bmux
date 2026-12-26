//! A playbook author's own program, described in a small TOML file: frames,
//! what keys and signals do on each, and which frame follows after a time.
//!
//! See the chapter on programs in `docs/playbooks.md`.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use bmux_error::{Context as _, Result, bail, ensure};
use serde::Deserialize;

use super::canvas::{Canvas, Color, Style};
use super::input::Event;
use super::model::{Cx, End, FullScreen, Model, View};
use super::step::{ProgramSignal, WallClock, exit_code};
use crate::drive::keys::{Key, KeyPress, parse_key};

/// The key name that stands for every key a frame does not list.
const ANY_KEY: &str = "any";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProgram {
    /// The frame shown first; the first one in the file without it.
    start: Option<String>,
    #[serde(default = "yes")]
    alternate_screen: bool,
    #[serde(default)]
    data: BTreeMap<String, String>,
    #[serde(default)]
    frame: Vec<RawFrame>,
}

const fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFrame {
    name: String,
    text: String,
    /// Row and column, from 0; without it the cursor is hidden.
    cursor: Option<(u16, u16)>,
    /// Milliseconds until `then`.
    after: Option<u64>,
    then: Option<String>,
    #[serde(default)]
    keys: BTreeMap<String, String>,
    #[serde(default)]
    signals: BTreeMap<String, String>,
}

/// What a reaction does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Go {
    Frame(usize),
    Exit(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String, Style),
    /// The value of this name when it is shown.
    Value(String, Style),
    NewLine,
}

#[derive(Debug, Clone)]
struct Frame {
    pieces: Vec<Piece>,
    cursor: Option<(u16, u16)>,
    after: Option<(u64, Go)>,
    keys: Vec<(KeyPress, Go)>,
    any_key: Option<Go>,
    signals: Vec<(ProgramSignal, Go)>,
}

/// A program read from a file, and the data it starts with.
pub struct Script {
    pub data: BTreeMap<String, String>,
    pub model: Box<dyn Model>,
}

/// Read a program file.
///
/// # Errors
/// It is not TOML, or names a frame, key, colour or signal that there is not.
pub fn load(source: &str) -> Result<Script> {
    let raw: RawProgram = bmux_toml::from_str(source).context("invalid program file")?;
    ensure!(
        !raw.frame.is_empty(),
        "a program needs at least one [[frame]]"
    );
    let mut names = BTreeMap::new();
    for (index, frame) in raw.frame.iter().enumerate() {
        ensure!(
            names.insert(frame.name.clone(), index).is_none(),
            "frame '{}' is there twice",
            frame.name
        );
    }
    let start = match &raw.start {
        Some(name) => *names
            .get(name)
            .with_context(|| format!("start names no frame: '{name}'"))?,
        None => 0,
    };
    let frames = raw
        .frame
        .into_iter()
        .map(|frame| {
            let name = frame.name.clone();
            read_frame(frame, &names).with_context(|| format!("frame '{name}'"))
        })
        .collect::<Result<Vec<_>>>()?;
    let show = Show {
        frames,
        current: start,
    };
    Ok(Script {
        data: raw.data,
        model: if raw.alternate_screen {
            Box::new(FullScreen::new(show))
        } else {
            Box::new(Lines(show))
        },
    })
}

fn read_frame(raw: RawFrame, names: &BTreeMap<String, usize>) -> Result<Frame> {
    let go = |target: &str| -> Result<Go> {
        if let Some(index) = names.get(target) {
            return Ok(Go::Frame(*index));
        }
        match target.split_once(' ').unwrap_or((target, "0")) {
            ("exit", code) => {
                Ok(Go::Exit(exit_code(code.trim().parse().with_context(
                    || format!("invalid exit code in '{target}'"),
                )?)?))
            }
            _ => bail!("'{target}' is neither a frame nor 'exit CODE'"),
        }
    };
    let after = match (raw.after, &raw.then) {
        (Some(ms), Some(then)) => Some((ms, go(then)?)),
        (None, None) => None,
        _ => bail!("after and then go together"),
    };
    let mut keys = Vec::new();
    let mut any_key = None;
    for (key, target) in &raw.keys {
        if key == ANY_KEY {
            any_key = Some(go(target)?);
        } else {
            keys.push((parse_key(key)?, go(target)?));
        }
    }
    let signals = raw
        .signals
        .iter()
        .map(|(signal, target)| Ok((ProgramSignal::parse(signal)?, go(target)?)))
        .collect::<Result<_>>()?;
    Ok(Frame {
        pieces: read_text(&raw.text)?,
        cursor: raw.cursor,
        after,
        keys,
        any_key,
        signals,
    })
}

/// Read a frame's text: `{bold fg=red}` starts a style, `{/}` ends it, `{{` is
/// a brace, and `${name}` a value (`$$` a dollar).
fn read_text(text: &str) -> Result<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut plain = String::new();
    let mut style = Style::PLAIN;
    let mut rest = text;
    let flush = |plain: &mut String, style, pieces: &mut Vec<Piece>| {
        if !plain.is_empty() {
            pieces.push(Piece::Text(std::mem::take(plain), style));
        }
    };
    while let Some(at) = rest.find(['{', '$', '\n']) {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("{{") {
            plain.push('{');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("$$") {
            plain.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix('\n') {
            flush(&mut plain, style, &mut pieces);
            pieces.push(Piece::NewLine);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("${") {
            let (name, after) = after.split_once('}').context("${ without }")?;
            flush(&mut plain, style, &mut pieces);
            pieces.push(Piece::Value(name.to_owned(), style));
            rest = after;
        } else if let Some(after) = rest.strip_prefix('{') {
            let (words, after) = after
                .split_once('}')
                .context("{ without }; write {{ for a brace")?;
            flush(&mut plain, style, &mut pieces);
            style = read_style(words)?;
            rest = after;
        } else {
            plain.push('$');
            rest = &rest[1..];
        }
    }
    plain.push_str(rest);
    flush(&mut plain, style, &mut pieces);
    Ok(pieces)
}

fn read_style(words: &str) -> Result<Style> {
    let mut style = Style::PLAIN;
    for word in words.split_whitespace() {
        match word {
            "/" => style = Style::PLAIN,
            "bold" => style.bold = true,
            "dim" => style.dim = true,
            "italic" => style.italic = true,
            "underline" => style.underline = true,
            "inverse" => style.inverse = true,
            "strike" => style.strike = true,
            _ => match word.split_once('=') {
                Some(("fg", color)) => style.fg = read_color(color)?,
                Some(("bg", color)) => style.bg = read_color(color)?,
                _ => bail!("unknown style '{word}'; write {{{{ for a brace"),
            },
        }
    }
    Ok(style)
}

fn read_color(name: &str) -> Result<Color> {
    const NAMES: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let named = |name: &str| {
        NAMES
            .iter()
            .position(|known| *known == name)
            .and_then(|index| u8::try_from(index).ok())
    };
    let hex = name
        .strip_prefix('#')
        .filter(|digits| digits.len() == 6)
        .and_then(|digits| u32::from_str_radix(digits, 16).ok());
    if let Some(rgb) = hex {
        let [_, r, g, b] = rgb.to_be_bytes();
        return Ok(Color::Rgb(r, g, b));
    }
    if let Some(index) = named(name) {
        return Ok(Color::Indexed(index));
    }
    if let Some(index) = name.strip_prefix("bright-").and_then(named) {
        return Ok(Color::Indexed(index + 8));
    }
    name.parse()
        .map(Color::Indexed)
        .ok()
        .with_context(|| format!("unknown colour '{name}'; use a name, 0 to 255 or #rrggbb"))
}

/// The frames and the one that is shown.
struct Show {
    frames: Vec<Frame>,
    current: usize,
}

impl Show {
    fn frame(&self) -> &Frame {
        &self.frames[self.current]
    }

    /// Go where a reaction leads; true when a frame is shown anew.
    fn go(&mut self, go: Go, cx: &mut Cx) -> bool {
        match go {
            Go::Exit(code) => {
                cx.exit(code);
                false
            }
            Go::Frame(index) => {
                self.current = index;
                self.wait(cx);
                true
            }
        }
    }

    fn wait(&self, cx: &mut Cx) {
        cx.wake = self.frame().after.map(|(ms, _)| cx.now + ms);
    }

    fn on_key(&self, press: KeyPress) -> Option<Go> {
        let same = |listed: &KeyPress| {
            // Shift is part of a character.
            *listed == press
                || matches!((listed.key, press.key), (Key::Char(a), Key::Char(b))
                    if listed.mods.shift
                        && a.to_ascii_uppercase() == b
                        && (listed.mods.ctrl, listed.mods.alt)
                            == (press.mods.ctrl, press.mods.alt))
        };
        let frame = self.frame();
        frame
            .keys
            .iter()
            .find(|(key, _)| same(key))
            .map(|(_, go)| *go)
            .or(frame.any_key)
    }

    fn on_event(&mut self, event: &Event, cx: &mut Cx) -> bool {
        let Event::Key(press) = event else {
            return false;
        };
        self.on_key(*press).is_some_and(|go| self.go(go, cx))
    }

    fn on_time(&mut self, cx: &mut Cx) -> bool {
        self.frame().after.is_some_and(|(_, go)| self.go(go, cx))
    }

    fn on_signal(&mut self, signal: ProgramSignal, cx: &mut Cx) -> bool {
        let reaction = self.frame().signals.iter().find(|(on, _)| *on == signal);
        if let Some((_, go)) = reaction {
            let go = *go;
            return self.go(go, cx);
        }
        cx.end = Some(End::Signal(signal));
        false
    }
}

fn value(name: &str, cx: &Cx) -> String {
    if let Some(value) = cx.text(name) {
        return value.to_owned();
    }
    let clock = WallClock::at(cx.now);
    match name {
        "clock" => format!("{:02}:{:02}:{:02}", clock.hour, clock.minute, clock.second),
        "date" => format!("{:04}-{:02}-{:02}", clock.year, clock.month, clock.day),
        "elapsed" => (cx.now - cx.started).to_string(),
        "cols" => cx.cols.to_string(),
        "rows" => cx.rows.to_string(),
        _ => String::new(),
    }
}

/// A frame's text with its values, by line.
fn lines(frame: &Frame, cx: &Cx) -> Vec<Vec<(String, Style)>> {
    let mut lines = vec![Vec::new()];
    for piece in &frame.pieces {
        let (text, style) = match piece {
            Piece::NewLine => {
                lines.push(Vec::new());
                continue;
            }
            Piece::Text(text, style) => (text.clone(), *style),
            Piece::Value(name, style) => (value(name, cx), *style),
        };
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                lines.push(Vec::new());
            }
            if let Some(line) = lines.last_mut() {
                line.push((part.to_owned(), style));
            }
        }
    }
    lines
}

impl View for Show {
    fn start(&mut self, cx: &mut Cx) {
        self.wait(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        self.on_event(&event, cx);
    }

    fn tick(&mut self, cx: &mut Cx) {
        self.on_time(cx);
    }

    fn signal(&mut self, signal: ProgramSignal, cx: &mut Cx) {
        self.on_signal(signal, cx);
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas) {
        for (row, line) in lines(self.frame(), cx).into_iter().enumerate() {
            let mut col = 0;
            for (text, style) in line {
                col = canvas.put(row, col, &text, style);
            }
        }
        canvas.cursor = self
            .frame()
            .cursor
            .map(|(row, col)| (usize::from(row), usize::from(col)))
            .filter(|(row, col)| *row < canvas.rows() && *col < canvas.cols());
    }
}

/// The same frames, each printed below the last on the main screen.
struct Lines(Show);

impl Lines {
    fn print(&self, cx: &mut Cx) {
        let text = lines(self.0.frame(), cx)
            .into_iter()
            .map(|line| {
                line.into_iter()
                    .fold(String::new(), |mut out, (text, style)| {
                        if style == Style::PLAIN {
                            out.push_str(&text);
                        } else {
                            // Writing to a string cannot fail.
                            let _ = write!(out, "{}{text}\x1b[0m", style.sgr());
                        }
                        out
                    })
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        cx.write(&text);
    }
}

impl Model for Lines {
    fn start(&mut self, cx: &mut Cx) {
        cx.write("\x1b[H\x1b[2J");
        self.0.wait(cx);
        self.print(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        if self.0.on_event(&event, cx) {
            self.print(cx);
        }
    }

    fn resized(&mut self, _cx: &mut Cx) {}

    fn tick(&mut self, cx: &mut Cx) {
        if self.0.on_time(cx) {
            self.print(cx);
        }
    }

    fn data_changed(&mut self, _changed: &[String], _cx: &mut Cx) {}

    fn signal(&mut self, signal: ProgramSignal, cx: &mut Cx) {
        if self.0.on_signal(signal, cx) {
            self.print(cx);
        }
    }

    fn leave(&mut self, _cx: &mut Cx) {}
}

#[cfg(test)]
mod tests {
    use super::super::builtin::tests::Bench;
    use super::*;

    const LOGIN: &str = r##"
start = "ask"
[data]
user = "ada"

[[frame]]
name = "ask"
text = """
{bold fg=#ff8800}Log in{/} as ${user}? {{y/n} $$5
size ${cols}x${rows}"""
cursor = [0, 7]
[frame.keys]
y = "wait"
q = "exit 3"
[frame.signals]
USR1 = "wait"

[[frame]]
name = "wait"
text = "wait ${clock}"
after = 1500
then = "done"

[[frame]]
name = "done"
text = "done after ${elapsed}"
[frame.keys]
any = "ask"
"##;

    fn bench(source: &str) -> Bench {
        let script = load(source).unwrap();
        let data = script
            .data
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<Vec<_>>();
        Bench::of(script.model, (40, 4), &data)
    }

    #[test]
    fn frames_follow_keys_time_signals_and_data() {
        let mut bench = bench(LOGIN);
        assert_eq!(bench.text(), "Log in as ada? {y/n} $5\nsize 40x4");
        assert_eq!(bench.cursor(), (0, 7));
        bench.keys("x").data(&[("user", "漢")]).resize(30, 5);
        assert_eq!(bench.text(), "Log in as 漢? {y/n} $5\nsize 30x5");
        bench.keys("y").advance(1499);
        assert_eq!(bench.text(), "wait 12:00:00");
        bench.advance(1);
        assert_eq!(bench.text(), "done after 1500");
        bench.keys("up");
        assert!(bench.text().starts_with("Log in"));
        bench.machine.signal(ProgramSignal::Usr1);
        bench.advance(0);
        assert!(bench.text().starts_with("wait"));
        bench.advance(1500).keys("z q");
        assert_eq!(bench.machine.end(), Some(End::Exit(3)));
    }

    #[test]
    fn a_line_program_prints_frame_below_frame() {
        let mut bench = bench(
            r#"
alternate_screen = false
[[frame]]
name = "one"
text = "one\n"
after = 10
then = "two"
[[frame]]
name = "two"
text = "{fg=red}two{/}\n"
after = 10
then = "exit"
"#,
        );
        bench.advance(10);
        assert_eq!(bench.text(), "one\ntwo");
        bench.advance(10);
        assert_eq!(bench.machine.end(), Some(End::Exit(0)));
    }

    #[test]
    fn mistakes_in_a_file_are_named() {
        for (source, message) in [
            ("", "at least one"),
            ("[[frame]]\nname='a'\ntext=''\ntxt=''", "txt"),
            (
                "[[frame]]\nname='a'\ntext=''\n[[frame]]\nname='a'\ntext=''",
                "twice",
            ),
            ("start='b'\n[[frame]]\nname='a'\ntext=''", "no frame"),
            (
                "[[frame]]\nname='a'\ntext=''\nkeys={q='b'}",
                "neither a frame",
            ),
            ("[[frame]]\nname='a'\ntext=''\nkeys={qq='a'}", "unknown key"),
            ("[[frame]]\nname='a'\ntext='{fg=pink}'", "unknown colour"),
            ("[[frame]]\nname='a'\ntext='{'", "without }"),
            ("[[frame]]\nname='a'\ntext=''\nafter=5", "go together"),
        ] {
            let error = format!("{:#}", load(source).err().unwrap());
            assert!(error.contains(message), "{source:?}: {error}");
        }
    }
}
