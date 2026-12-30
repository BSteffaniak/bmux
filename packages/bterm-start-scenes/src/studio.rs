//! The words and pictures the scenes hang up, painted ahead of the frames that show them.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use bmux_start_screen::{Card, Session, SessionState, StartScreen};

use crate::ink::{self, Ink, Pen, Pixels, Type};
use crate::kit::smooth;
use crate::painter::{APPEARS, Painter};
use crate::stage::Inker;

/// How long a frame waits for its words, all together: most are painted in less.
const PATIENCE: Duration = Duration::from_millis(3);
/// How many cards on each side of the chosen one are painted as large as the window, to be gone
/// into. Others are never seen that close.
const NEAR: usize = 2;
/// By how much the pictures of all others are smaller.
const SMALLER: u32 = 3;

/// Paints one thing.
type Work = Box<dyn FnOnce(&Pen) -> Pixels + Send>;

#[derive(Clone, PartialEq, Eq, Hash)]
enum Lettering {
    Words {
        text: String,
        pixels: u32,
        weight: u16,
        face: ink::Face,
    },
    /// One of bterm's name, by its place and height.
    Letter(usize, u32),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Pictured {
    id: String,
    size: [u32; 2],
}

pub struct Studio {
    lettering: Painter<Lettering, Work, Ink>,
    pictures: Painter<Pictured, Work, Ink>,
    size: [u32; 2],
    /// Until when this frame waits for words.
    until: Instant,
}

/// Something to hang up, and how much of it is there already, from 0 to 1.
pub type Shown = Option<(Ink, f32)>;

fn appearing((ink, age): (Ink, f32)) -> (Ink, f32) {
    (ink, smooth(0.0, APPEARS, age))
}

impl Studio {
    pub fn new(inker: &Inker) -> Self {
        // The letters are read by whichever painter needs them first.
        let pen = Arc::new(LazyLock::new(Pen::new));
        let paints = || {
            let (pen, inker) = (Arc::clone(&pen), inker.clone());
            move |work: Work| inker.ink(&work(&pen))
        };
        Self {
            lettering: Painter::new("start words", paints()),
            pictures: Painter::new("start pictures", paints()),
            size: [1; 2],
            until: Instant::now(),
        }
    }

    /// A frame of `size` begins, `seconds` after the last one, that shows cards of `screen`.
    pub fn begin(&mut self, seconds: f32, screen: &StartScreen, size: [u32; 2]) {
        self.until = Instant::now() + PATIENCE;
        self.size = size;
        self.lettering.begin(seconds);
        self.pictures.begin(seconds);
        // The chosen card first and its neighbours next, so that each is there before somebody
        // gets to it.
        let mut cards: Vec<_> = (0..).zip(screen.cards()).collect();
        cards.sort_by_key(|(at, _)| screen.selected().abs_diff(*at));
        let small = size.map(|side| side.div_ceil(SMALLER));
        for near in [false, true] {
            for (at, card) in &cards {
                let far = screen.selected().abs_diff(*at) > NEAR;
                if let Card::Session(session) = card
                    && !(near && far)
                {
                    self.painted(session, if near { size } else { small });
                }
            }
        }
    }

    fn painted(&mut self, session: &Session, size: [u32; 2]) -> Shown {
        let id = session.id.clone();
        self.pictures.get(&Pictured { id, size }, || {
            let picture = session.picture.clone();
            let known = session.state == SessionState::Running;
            Box::new(move |pen| pen.picture(&picture, size, known))
        })
    }

    /// What `session` looks like, as sharp as it is there by now.
    pub fn picture(&mut self, session: &Session) -> Shown {
        let small = self.painted(session, self.size.map(|side| side.div_ceil(SMALLER)));
        let id = session.id.clone();
        let size = self.size;
        let large = self.pictures.kept(&Pictured { id, size });
        let age = |shown: &Shown| shown.as_ref().map_or(0.0, |(_, age)| *age);
        let age = age(&small).max(age(&large));
        large.or(small).map(|(ink, _)| appearing((ink, age)))
    }

    /// `text` in white.
    pub fn words(&mut self, text: &str, set: Type) -> Shown {
        let key = Lettering::Words {
            text: text.to_owned(),
            pixels: set.pixels.to_bits(),
            weight: set.weight,
            face: set.face,
        };
        let text = text.to_owned();
        let work = || -> Work { Box::new(move |pen| pen.words(&text, set)) };
        let shown = self.lettering.hurry(&key, self.until, work);
        shown.map(appearing)
    }

    /// The letter at `at` of bterm's name, a small one `height` pixels tall.
    pub fn letter(&mut self, at: usize, height: f32) -> Shown {
        let key = Lettering::Letter(at, height.to_bits());
        let work = || -> Work { Box::new(move |_| ink::letter(at, height)) };
        let shown = self.lettering.hurry(&key, self.until, work);
        shown.map(appearing)
    }

    /// Whether something the last frame wanted is still to come.
    pub fn pending(&self) -> bool {
        self.lettering.pending() || self.pictures.pending()
    }

    /// Wait until everything the last frame wanted is there.
    pub fn finish(&self) {
        self.lettering.finish();
        self.pictures.finish();
    }
}
