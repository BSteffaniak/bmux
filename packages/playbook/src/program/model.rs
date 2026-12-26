//! What a program is to the engine: something that reacts to input, time, data
//! and signals by writing bytes, and to nothing else. It sees no clock, no
//! random source and no file but what its [`Cx`] gives it, which is why it
//! writes the same bytes in every run.

use std::collections::BTreeMap;

use super::canvas::Canvas;
use super::input::Event;
use super::step::ProgramSignal;

/// How a program ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exit(i32),
    Signal(ProgramSignal),
}

/// Random numbers from the playbook's seed (`SplitMix64`).
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    /// A number below `bound`, which is not zero.
    pub const fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    pub fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        let count = u64::try_from(from.len()).unwrap_or(u64::MAX).max(1);
        &from[usize::try_from(self.below(count)).unwrap_or(0)]
    }
}

/// A program's surroundings, all of them from the playbook.
#[derive(Debug)]
pub struct Cx {
    /// Milliseconds since 1970 on the program's clock.
    pub now: u64,
    pub started: u64,
    pub cols: usize,
    pub rows: usize,
    pub rng: Rng,
    pub data: BTreeMap<String, String>,
    /// When the program wants to be told that time passed.
    pub wake: Option<u64>,
    pub end: Option<End>,
    out: Vec<u8>,
}

impl Cx {
    pub const fn new(now: u64, seed: u64, data: BTreeMap<String, String>) -> Self {
        Self {
            now,
            started: now,
            cols: 0,
            rows: 0,
            rng: Rng::new(seed),
            data,
            wake: None,
            end: None,
            out: Vec::new(),
        }
    }

    pub fn write(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// A value of the playbook's; an empty one counts as none.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.data
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// The number a value holds, or `default` without one. It is never so large
    /// that adding it to the clock overflows.
    pub fn number(&self, key: &str, default: u64) -> u64 {
        self.text(key)
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(default)
            .min(u64::from(u32::MAX))
    }

    pub const fn exit(&mut self, code: i32) {
        self.end = Some(End::Exit(code));
    }
}

/// A program. Every call may write and may end it; between calls it does not
/// exist, as far as anyone can tell.
pub trait Model: Send {
    /// The terminal has its size; show the first screen.
    fn start(&mut self, cx: &mut Cx);
    fn input(&mut self, event: Event, cx: &mut Cx);
    fn resized(&mut self, cx: &mut Cx);
    /// The time asked for with [`Cx::wake`] has come.
    fn tick(&mut self, cx: &mut Cx);
    /// These values changed.
    fn data_changed(&mut self, changed: &[String], cx: &mut Cx);
    /// Without a say of its own, a signal ends a program.
    fn signal(&mut self, signal: ProgramSignal, cx: &mut Cx) {
        cx.end = Some(End::Signal(signal));
    }
    /// Put the terminal back as it was; the program ends.
    fn leave(&mut self, cx: &mut Cx);
}

/// Terminal modes a full-screen program asks for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Modes {
    pub mouse: bool,
    pub paste: bool,
}

/// A program that draws whole screens; [`FullScreen`] does the rest.
pub trait View: Send {
    fn modes(&self) -> Modes {
        Modes::default()
    }
    fn start(&mut self, _cx: &mut Cx) {}
    fn input(&mut self, event: Event, cx: &mut Cx);
    fn tick(&mut self, _cx: &mut Cx) {}
    fn data_changed(&mut self, _changed: &[String], _cx: &mut Cx) {}
    fn signal(&mut self, signal: ProgramSignal, cx: &mut Cx) {
        cx.end = Some(End::Signal(signal));
    }
    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas);
    /// Bytes to follow a drawing, as an image. They are sent when they change
    /// and after the screen was cleared.
    fn picture(&self, _cx: &Cx) -> Option<String> {
        None
    }
}

/// Runs a [`View`] on the alternate screen and writes only what changed.
pub struct FullScreen<V> {
    view: V,
    shown: Option<Canvas>,
    picture: Option<String>,
}

impl<V: View> FullScreen<V> {
    pub const fn new(view: V) -> Self {
        Self {
            view,
            shown: None,
            picture: None,
        }
    }

    fn draw(&mut self, cx: &mut Cx) {
        if cx.end.is_some() {
            return;
        }
        let mut canvas = Canvas::new(cx.cols, cx.rows);
        self.view.draw(cx, &mut canvas);
        let picture = self.view.picture(cx);
        if self.picture.is_some() && picture != self.picture {
            // Clearing the screen is what takes any kind of image away.
            self.shown = None;
        }
        let changes = canvas.changes(self.shown.as_ref());
        cx.write(&changes);
        if picture != self.picture || self.shown.is_none() {
            if let Some(picture) = &picture {
                cx.write("\x1b7");
                cx.write(picture);
                cx.write("\x1b8");
            }
            self.picture = picture;
        }
        self.shown = Some(canvas);
    }
}

impl<V: View> Model for FullScreen<V> {
    fn start(&mut self, cx: &mut Cx) {
        let modes = self.view.modes();
        cx.write("\x1b[?1049h");
        if modes.mouse {
            cx.write("\x1b[?1002h\x1b[?1006h");
        }
        if modes.paste {
            cx.write("\x1b[?2004h");
        }
        self.view.start(cx);
        self.draw(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        self.view.input(event, cx);
        self.draw(cx);
    }

    fn resized(&mut self, cx: &mut Cx) {
        self.shown = None;
        self.draw(cx);
    }

    fn tick(&mut self, cx: &mut Cx) {
        self.view.tick(cx);
        self.draw(cx);
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        self.view.data_changed(changed, cx);
        self.draw(cx);
    }

    fn signal(&mut self, signal: ProgramSignal, cx: &mut Cx) {
        self.view.signal(signal, cx);
        self.draw(cx);
    }

    fn leave(&mut self, cx: &mut Cx) {
        let modes = self.view.modes();
        if modes.paste {
            cx.write("\x1b[?2004l");
        }
        if modes.mouse {
            cx.write("\x1b[?1006l\x1b[?1002l");
        }
        cx.write("\x1b[0m\x1b[?1049l\x1b[?25h");
    }
}
