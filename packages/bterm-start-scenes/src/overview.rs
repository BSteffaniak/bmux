//! What a whole session looks like: the tab used last, others beside it, and what there is in
//! which workspace below them.
#![allow(clippy::cast_precision_loss)] // a few rows

use bmux_canvas::Canvas2d;
use bmux_start_screen::{Session, Tab};

use crate::ink::{Pen, Pixels, WORDS};

/// How much of the picture's width and height the tab used last takes, from the top left corner.
/// It keeps the window's shape, so that one can go into it.
const FRONT: f32 = 0.75;
/// How many places there are beside it for others.
const BESIDE: usize = 4;
/// How many rows of names are below it.
const ROWS: usize = 3;

const BACK: &str = "#05080b";
const EDGE: &str = "#22303c";
const LIT: &str = "#ffb870";
const PLAIN: &str = "#a9b7c2";
const QUIET: &str = "#5f7686";

/// How much of `session`'s picture is the tab one goes into.
pub const fn front(session: &Session) -> f32 {
    if session.tabs.len() > 1 { FRONT } else { 1.0 }
}

/// Paint `session`, as large as `size`.
pub fn paint(pen: &Pen, session: &Session, size: [u32; 2]) -> Pixels {
    let mut canvas = pen.canvas(size[0], size[1]);
    let [width, height] = size.map(f64::from);
    canvas.set_fill_color(BACK);
    canvas.fill_rect(0.0, 0.0, width, height);
    let tabs = session.recent();
    let part = f64::from(front(session));
    if let Some(tab) = tabs.first() {
        pen.picture(
            &mut canvas,
            &tab.picture,
            [0.0, 0.0, width * part, height * part],
        );
    }
    if tabs.len() > 1 {
        let rule = (height * 0.0015).max(1.0);
        canvas.set_fill_color(EDGE);
        canvas.fill_rect(width * part, 0.0, rule, height * part);
        canvas.fill_rect(0.0, height * part, width * part, rule);
        beside(pen, &mut canvas, &tabs[1..], [width, height]);
        below(&mut canvas, session, tabs[0], [width, height]);
    }
    Pixels::of(&canvas, true)
}

/// Those used before it, small.
fn beside(pen: &Pen, canvas: &mut Canvas2d, tabs: &[&Tab], [width, height]: [f64; 2]) {
    let left = width * f64::from(FRONT);
    let room = [width - left, height / 4.0];
    let small = height * 0.024;
    // As the window is shaped, with its name below.
    let tall = room[1] - small * 2.6;
    let wide = (tall * width / height).min(room[0] * 0.90);
    let tall = wide * height / width;
    // The last place counts those that have none.
    let shown = if tabs.len() > BESIDE {
        BESIDE - 1
    } else {
        tabs.len()
    };
    let mut top = small * 0.8;
    for tab in &tabs[..shown] {
        let x = left + (room[0] - wide) / 2.0;
        framed(canvas, [x, top, wide, tall], height * 0.0015);
        pen.picture(canvas, &tab.picture, [x, top, wide, tall]);
        canvas.set_font(&format!("500 {small}px \"{WORDS}\", system-ui"));
        canvas.set_letter_spacing("0px");
        canvas.set_fill_color(QUIET);
        let name = fitting(canvas, &tab.name, wide);
        canvas.fill_text(&name, x, top + tall + small * 1.25, None);
        top += room[1];
    }
    if shown < tabs.len() {
        let x = left + (room[0] - wide) / 2.0;
        framed(canvas, [x, top, wide, tall], height * 0.0015);
        canvas.set_fill_color(BACK);
        canvas.fill_rect(x, top, wide, tall);
        let more = format!("+{}", tabs.len() - shown);
        let size = tall * 0.34;
        canvas.set_font(&format!("300 {size}px \"{WORDS}\", system-ui"));
        canvas.set_fill_color(PLAIN);
        let at = x + (wide - canvas.measure_text(&more).width) / 2.0;
        canvas.fill_text(&more, at, top + tall / 2.0 + size * 0.35, None);
    }
}

fn framed(canvas: &mut Canvas2d, [x, y, width, height]: [f64; 4], rule: f64) {
    let rule = rule.max(1.0);
    canvas.set_fill_color(EDGE);
    canvas.fill_rect(x - rule, y - rule, width + rule * 2.0, height + rule * 2.0);
}

/// What there is besides: every workspace with its tabs, or with their number where there are too
/// many workspaces for a row each.
fn below(canvas: &mut Canvas2d, session: &Session, now: &Tab, [width, height]: [f64; 2]) {
    let margin = width * 0.018;
    let row = height * (1.0 - f64::from(FRONT)) * 0.27;
    let mut names = Names {
        canvas,
        size: row * 0.50,
        row,
        left: margin,
        right: width * f64::from(FRONT) - margin,
        first: height * (f64::from(FRONT) + 0.030) + row * 0.62,
        at: [margin, 0.0],
    };
    let workspaces = session.workspaces();
    let few = workspaces.len() <= ROWS;
    for (at, (name, tabs)) in workspaces.iter().enumerate() {
        if few {
            names.at = [names.left, at as f64];
            let last = if workspaces.len() == 1 { ROWS - 1 } else { at };
            if !name.is_empty() {
                names.put(name, 600, PLAIN);
            }
            for (at, tab) in tabs.iter().enumerate() {
                let current = std::ptr::eq(tab, now);
                let color = if current { LIT } else { QUIET };
                if !names.fits(&tab.name, last, tabs.len() - at - 1) {
                    names.rest(tabs.len() - at, last);
                    break;
                }
                names.put(&tab.name, 400, color);
            }
        } else {
            let count = tabs.len().to_string();
            let told = format!("{name}  {count}");
            if !names.fits(&told, ROWS - 1, workspaces.len() - at - 1) {
                names.rest(workspaces.len() - at, ROWS - 1);
                break;
            }
            let current = tabs.iter().any(|tab| std::ptr::eq(tab, now));
            names.put(name, 600, if current { LIT } else { PLAIN });
            names.at[0] -= names.size * 0.65;
            names.put(&count, 400, QUIET);
        }
    }
}

/// Writes names one after another in rows.
struct Names<'a> {
    canvas: &'a mut Canvas2d,
    size: f64,
    row: f64,
    left: f64,
    right: f64,
    /// The baseline of the first row.
    first: f64,
    /// Where the next one goes: from the left, and in which row.
    at: [f64; 2],
}

impl Names<'_> {
    fn cut(&mut self, name: &str, weight: u16) -> (String, f64) {
        let font = format!("{weight} {}px \"{WORDS}\", system-ui", self.size);
        self.canvas.set_font(&font);
        self.canvas.set_letter_spacing("0px");
        let name = fitting(self.canvas, name, (self.right - self.left) * 0.3);
        let wide = self.canvas.measure_text(&name).width;
        (name, wide)
    }

    /// Whether there is room for `name` until the row `last`, and for the count of the `others`
    /// after it. Goes to the next row where it must.
    fn fits(&mut self, name: &str, last: usize, others: usize) -> bool {
        let (_, wide) = self.cut(name, 600);
        let last = last as f64;
        let count = if others > 0 && self.at[1] >= last {
            self.size * 2.4
        } else {
            0.0
        };
        if self.at[0] + wide + count <= self.right {
            return true;
        }
        if self.at[1] >= last {
            return false;
        }
        self.at = [self.left, self.at[1] + 1.0];
        true
    }

    fn put(&mut self, name: &str, weight: u16, color: &str) {
        let (name, wide) = self.cut(name, weight);
        self.canvas.set_fill_color(color);
        let [x, row] = self.at;
        let baseline = row.mul_add(self.row, self.first);
        self.canvas.fill_text(&name, x, baseline, None);
        self.at[0] += wide + self.size * 1.1;
    }

    /// Say at the end of the row `last` that there are `more`.
    fn rest(&mut self, more: usize, last: usize) {
        let more = format!("+{more}");
        let (_, wide) = self.cut(&more, 400);
        self.at = [self.right - wide, last as f64];
        self.put(&more, 400, QUIET);
    }
}

/// `text`, cut to `room`.
fn fitting(canvas: &Canvas2d, text: &str, room: f64) -> String {
    let mut kept: Vec<char> = text.chars().collect();
    if canvas.measure_text(text).width <= room {
        return text.to_owned();
    }
    while kept.pop().is_some() {
        let cut = kept.iter().collect::<String>() + "…";
        if canvas.measure_text(&cut).width <= room {
            return cut;
        }
    }
    String::new()
}
