//! Where the sessions stand, and what the mouse is over.

use bmux_start_screen::{Card, Picture, Session, SessionState, Spring, StartScreen};

use crate::canvas::{Area, Canvas, Ink, fit, width};
use crate::sky::{Colors, Sky};

/// Something that can be clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    Card(usize),
    Accept,
    Always,
}

/// Terminals smaller than this get a list: a session's picture needs room.
const PICTURES: (i32, i32) = (64, 22);

pub struct View {
    /// Which session is in the middle.
    along: Spring,
    /// How far the chosen one is opened, from 0 to 1.
    peek: Spring,
    /// How far everything is there, from 0 to 1.
    shown: Spring,
    /// Seconds the sky moved.
    time: f32,
    pub over: Option<Spot>,
    spots: Vec<(Spot, Area)>,
}

impl View {
    pub fn new() -> Self {
        let mut shown = Spring::new(0.0, 0.7, 0.0);
        shown.goal = 1.0;
        Self {
            along: Spring::new(0.0, 0.38, 0.08),
            peek: Spring::new(0.0, 0.34, 0.0),
            shown,
            time: 0.0,
            over: None,
            spots: Vec::new(),
        }
    }

    /// Go on for `seconds`; the sky only moves with `ambient`. Whether anything is on its way.
    #[allow(clippy::cast_precision_loss)] // a few sessions
    pub fn advance(&mut self, screen: &StartScreen, seconds: f32, ambient: bool) -> bool {
        self.along.goal = screen.selected() as f32;
        self.peek.goal = if screen.peeks() { 1.0 } else { 0.0 };
        if ambient {
            self.time += seconds;
        }
        let mut moves = false;
        for spring in [&mut self.along, &mut self.peek, &mut self.shown] {
            moves |= spring.advance(seconds);
        }
        moves
    }

    /// Be where it goes at once.
    pub fn settle(&mut self) {
        for spring in [&mut self.along, &mut self.peek, &mut self.shown] {
            spring.settle();
        }
    }

    /// What is at a cell, the frontmost of it.
    pub fn spot(&self, x: u16, y: u16) -> Option<Spot> {
        let mut spots = self.spots.iter().rev();
        spots
            .find(|(_, area)| area.has(i32::from(x), i32::from(y)))
            .map(|(spot, _)| *spot)
    }

    pub fn draw(&mut self, screen: &StartScreen, columns: u16, rows: u16) -> Canvas {
        let sky = Sky::number(screen.scene());
        let colors = sky.colors();
        let (columns, rows) = (i32::from(columns), i32::from(rows));
        let (time, along, shown) = (
            self.time,
            self.along.value,
            self.shown.value.clamp(0.0, 1.0),
        );
        let mut canvas = Canvas::new(columns, rows, |x, y| {
            let ink = sky.at(x, y, [columns, 2 * rows], time, along);
            colors.ground.to(ink, shown)
        });
        for y in 0..rows {
            for x in 0..columns {
                if let Some((look, bright)) = sky.star(x, y, rows, time, along) {
                    let ink = canvas.behind(x, y).to(colors.bright, bright * shown);
                    canvas.write(x, y, 1, look, ink, false);
                }
            }
        }
        self.spots.clear();
        if columns < 8 || rows < 4 {
            return canvas;
        }
        let whole = Area {
            x: 0,
            y: 0,
            columns,
            rows,
        };
        if columns < PICTURES.0 || rows < PICTURES.1 {
            self.list(&mut canvas, screen, whole, colors);
        } else {
            self.row(&mut canvas, screen, whole, colors);
        }
        canvas
    }

    fn mark(&mut self, spot: Spot, area: Area) {
        self.spots.push((spot, area));
    }

    /// Sessions in a row, the chosen one in the middle and nearest.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // cells
    fn row(&mut self, canvas: &mut Canvas, screen: &StartScreen, whole: Area, colors: Colors) {
        let tall = whole.rows >= 30;
        self.head(canvas, screen, whole, colors, if tall { 2 } else { 1 });
        // Below: title, details, the button, a gap, always, keys.
        let below = if tall { 9 } else { 7 };
        let top = if tall { 4 } else { 3 };
        let room = whole.rows - top - below;
        let peek = self.peek.value.clamp(0.0, 1.0);
        let grow = |from: f32, to: f32| ((to - from).mul_add(peek, from)).round() as i32;
        let high = grow((room as f32 * 0.86).min(24.0), room as f32);
        let wide = grow(
            (whole.columns as f32 * 0.52)
                .min(high as f32 * 3.4)
                .min(92.0),
            whole.columns as f32 - 6.0,
        );
        let middle = whole.columns as f32 / 2.0;
        let step = wide as f32 * 0.74 + 3.0;
        let cards: Vec<_> = screen.cards().collect();
        let mut order: Vec<usize> = (0..cards.len()).collect();
        let along = self.along.value;
        let away = |at: usize| at as f32 - along;
        // The nearest is drawn last.
        order.sort_by(|a, b| away(*b).abs().total_cmp(&away(*a).abs()));
        for at in order {
            let away = away(at);
            let far = away.abs().min(3.0);
            if far > 2.6 || (peek > 0.5 && far > 0.6) {
                continue;
            }
            let size = 0.26_f32.mul_add(-far.min(1.6), 1.0);
            let (columns, rows) = (
                ((wide as f32 * size).round() as i32).max(12),
                ((high as f32 * size).round() as i32).max(5),
            );
            // They come up out of the ground at first.
            let rise = ((1.0 - self.shown.value) * 6.0 * (1.0 + far)).round() as i32;
            let area = Area {
                x: (step * away).mul_add(1.0, middle).round() as i32 - columns / 2,
                y: top + (room - rows) / 2 + rise,
                columns,
                rows,
            };
            let near = 1.0 - (far / 1.2).min(1.0);
            let hover = self.over == Some(Spot::Card(at));
            card(canvas, &cards[at], area, colors, near, hover);
            self.mark(Spot::Card(at), area);
        }
        self.words(canvas, screen, whole, colors, whole.rows - below);
    }

    /// The name of the program, or what is looked for.
    fn head(&self, canvas: &mut Canvas, screen: &StartScreen, whole: Area, colors: Colors, y: i32) {
        if screen.filter().is_empty() {
            name(canvas, whole, y, colors, self.time);
        } else {
            let found = screen.cards().count() - 1;
            let text = format!("⌕  {}▏   {found} found", screen.filter());
            canvas.center(whole, y, &text, colors.accent, true);
        }
    }

    /// What there is to say of the chosen one, from row `y` on, and what can be done.
    fn words(
        &mut self,
        canvas: &mut Canvas,
        screen: &StartScreen,
        whole: Area,
        colors: Colors,
        y: i32,
    ) {
        let told = screen.told();
        canvas.center(whole, y, &told.title, colors.bright, true);
        let line = match screen.notice() {
            Some(notice) => (notice.to_owned(), colors.accent),
            None => (told.line("  ·  "), colors.quiet),
        };
        canvas.center(whole, y + 1, &line.0, line.1, false);
        let tall = whole.rows >= 30;
        let y = y + if tall { 3 } else { 2 };
        self.button(canvas, told.accept, whole, colors, y);
        let mut foot = whole.rows - if tall { 3 } else { 2 };
        let always = if screen.always() {
            "◉  Always do this"
        } else {
            "○  Always do this"
        };
        let at = Area {
            x: (whole.columns - width(always)) / 2,
            y: foot,
            columns: width(always),
            rows: 1,
        };
        let lit = screen.always() || self.over == Some(Spot::Always);
        let ink = if lit { colors.accent } else { colors.quiet };
        canvas.write(at.x, at.y, at.columns, always, ink, false);
        self.mark(Spot::Always, at);
        foot += 1;
        keys(canvas, screen, whole, colors, foot, ("← →", "go"));
    }

    fn button(&mut self, canvas: &mut Canvas, accept: &str, whole: Area, colors: Colors, y: i32) {
        let text = format!("  {accept}  ⏎  ");
        let area = Area {
            x: (whole.columns - width(&text)) / 2,
            y,
            columns: width(&text),
            rows: 1,
        };
        let over = self.over == Some(Spot::Accept);
        canvas.glow(area, 9, colors.accent, if over { 0.30 } else { 0.16 });
        canvas.cover(area, colors.accent, if over { 0.0 } else { 0.12 });
        canvas.write(area.x, y, area.columns, &text, colors.ground, true);
        self.mark(Spot::Accept, area);
    }

    /// Sessions below each other, for little room.
    fn list(&mut self, canvas: &mut Canvas, screen: &StartScreen, whole: Area, colors: Colors) {
        self.head(canvas, screen, whole, colors, 0);
        let area = Area {
            x: 1,
            y: 2,
            columns: whole.columns - 2,
            rows: (whole.rows - 5).max(1),
        };
        let cards: Vec<_> = screen.cards().collect();
        let count = i32::try_from(cards.len()).unwrap_or(i32::MAX);
        let chosen = i32::try_from(screen.selected()).unwrap_or(0);
        let first = (chosen - area.rows / 2).clamp(0, (count - area.rows).max(0));
        for (at, y) in (first..count).zip(area.y..area.y + area.rows) {
            let index = usize::try_from(at).unwrap_or(0);
            let row = Area { y, rows: 1, ..area };
            let here = at == chosen;
            if here {
                canvas.cover(row, colors.accent, 0.72);
                // For a terminal without colors, too.
                canvas.write(row.x, y, 1, "›", colors.bright, true);
            }
            let (mark, title, more) = match &cards[index] {
                Card::Session(session) => (mark(session), session.name.clone(), told(session)),
                Card::Fresh => ("+", "Something new".to_owned(), String::new()),
            };
            let ink = if here { colors.bright } else { colors.quiet };
            let after = canvas.write(row.x + 1, y, 2, mark, colors.accent, false) + 1;
            let left = row.x + row.columns - after - 1;
            let end = canvas.write(after, y, left, &fit(&title, left), ink, here);
            let left = row.x + row.columns - end - 3;
            if left > 6 {
                canvas.write(end + 2, y, left, &fit(&more, left), colors.quiet, false);
            }
            self.mark(Spot::Card(index), row);
        }
        let y = whole.rows - 2;
        let text = screen
            .notice()
            .map_or_else(|| format!("⏎ {}", screen.told().accept), str::to_owned);
        canvas.center(whole, y, &text, colors.accent, true);
        self.mark(
            Spot::Accept,
            Area {
                y,
                rows: 1,
                ..whole
            },
        );
        keys(canvas, screen, whole, colors, y + 1, ("↑ ↓", "go"));
    }
}

const fn mark(session: &Session) -> &'static str {
    match session.state {
        SessionState::Running => "●",
        SessionState::Saved => "◌",
    }
}

/// A session in one line.
fn told(session: &Session) -> String {
    let programs = session.programs().join(", ");
    let parts = [&session.place, &session.extent(), &programs, &session.used];
    let parts: Vec<_> = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(String::as_str)
        .collect();
    parts.join(" · ")
}

#[allow(clippy::cast_precision_loss)] // letters
fn name(canvas: &mut Canvas, whole: Area, y: i32, colors: Colors, time: f32) {
    let letters = ["b", "m", "u", "x"];
    let start = (whole.columns - 10) / 2;
    for (at, letter) in (0..).zip(letters) {
        let way = 0.5_f32.mul_add(libm::sinf((at as f32).mul_add(0.9, -time * 0.8)), 0.5);
        canvas.write(
            start + 3 * at,
            y,
            1,
            letter,
            colors.accent.to(colors.other, way),
            true,
        );
    }
}

fn keys(
    canvas: &mut Canvas,
    screen: &StartScreen,
    whole: Area,
    colors: Colors,
    y: i32,
    along: (&'static str, &'static str),
) {
    let mut hints = screen.hints(along);
    let long = |hints: &[(&str, &str)]| {
        let each = hints.iter().map(|(key, does)| width(key) + width(does) + 1);
        each.sum::<i32>() + 3 * i32::try_from(hints.len().saturating_sub(1)).unwrap_or(0)
    };
    // The last ones are the least needed.
    while hints.len() > 1 && long(&hints) > whole.columns - 2 {
        hints.pop();
    }
    let mut x = (whole.columns - long(&hints)) / 2;
    for (key, does) in hints {
        x = canvas.write(
            x,
            y,
            whole.columns,
            key,
            colors.bright.to(colors.quiet, 0.35),
            false,
        ) + 1;
        x = canvas.write(
            x,
            y,
            whole.columns,
            does,
            colors.quiet.to(colors.ground, 0.25),
            false,
        ) + 3;
    }
}

#[allow(clippy::cast_precision_loss)] // cells
fn card(canvas: &mut Canvas, card: &Card<'_>, area: Area, colors: Colors, near: f32, hover: bool) {
    let lift = if hover { 0.5_f32.max(near) } else { near };
    canvas.glow(area, 10, colors.accent, 0.13 * lift);
    canvas.cover(area, colors.ground, 0.30 - 0.18 * near);
    let dim = |ink: Ink| ink.to(colors.ground, 0.62 * (1.0 - lift));
    canvas.frame(area, |x, y| {
        let way = ((x - area.x) as f32 / area.columns as f32
            + (y - area.y) as f32 / area.rows as f32)
            / 2.0;
        dim(colors.accent.to(colors.other, way)).to(colors.ground, 0.35 * (1.0 - near))
    });
    let inside = area.within(1);
    match card {
        Card::Session(session) => {
            let front = session.recent().first().copied();
            if let Some(tab) = front {
                picture(canvas, &tab.picture, inside, colors, dim, session.state);
            }
            let title = format!(
                " {} {} ",
                mark(session),
                fit(&session.name, area.columns - 10)
            );
            canvas.write(
                area.x + 2,
                area.y,
                area.columns - 4,
                &title,
                dim(colors.bright),
                near > 0.5,
            );
            let extent = session.extent();
            let extent = format!(" {extent} ");
            if width(&extent) > 2 && width(&extent) < area.columns - 4 {
                let x = area.x + area.columns - 2 - width(&extent);
                let y = area.y + area.rows - 1;
                canvas.write(x, y, width(&extent), &extent, dim(colors.quiet), false);
            }
        }
        Card::Fresh => {
            let y = area.y + area.rows / 2;
            canvas.center(inside, y - 1, "+", dim(colors.accent), true);
            canvas.center(inside, y + 1, "Something new", dim(colors.quiet), false);
        }
    }
}

/// The panes of a tab where they stand, each with the end of what it shows, at its true size.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // cells
fn picture(
    canvas: &mut Canvas,
    picture: &Picture,
    area: Area,
    colors: Colors,
    dim: impl Fn(Ink) -> Ink,
    state: SessionState,
) {
    if picture.columns == 0 || picture.rows == 0 {
        return;
    }
    let across = area.columns as f32 / f32::from(picture.columns);
    let down = area.rows as f32 / f32::from(picture.rows);
    for pane in &picture.panes {
        let left = area.x + (f32::from(pane.column) * across).round() as i32;
        let top = area.y + (f32::from(pane.row) * down).round() as i32;
        let right = area.x + (f32::from(pane.column + pane.columns) * across).round() as i32;
        let bottom = area.y + (f32::from(pane.row + pane.rows) * down).round() as i32;
        let line = dim(colors.quiet.to(colors.ground, 0.55));
        // A line where another pane is beside or below.
        let beside = right < area.x + area.columns;
        let below = bottom < area.y + area.rows;
        if beside {
            for y in top..bottom {
                canvas.write(right - 1, y, 1, "│", line, false);
            }
        }
        if below {
            for x in left..right {
                canvas.write(x, bottom - 1, 1, "─", line, false);
            }
        }
        let own = Area {
            x: left + 1,
            y: top,
            columns: right - left - 1 - i32::from(beside),
            rows: bottom - top - i32::from(below),
        };
        if own.columns < 3 || own.rows < 1 {
            continue;
        }
        if pane.text.is_empty() || state == SessionState::Saved {
            canvas.center(
                own,
                own.y + own.rows / 2,
                &pane.program,
                dim(colors.quiet),
                false,
            );
            continue;
        }
        let last = pane
            .text
            .iter()
            .map(|text| i32::from(text.row))
            .max()
            .unwrap_or(0);
        let first = (last + 1 - own.rows).max(0);
        for text in &pane.text {
            let y = own.y + i32::from(text.row) - first;
            let x = own.x + i32::from(text.column.saturating_sub(1));
            if y < own.y || y >= own.y + own.rows {
                continue;
            }
            let given = text.color;
            let ink =
                Ink::of(u32::from(given.0) << 16 | u32::from(given.1) << 8 | u32::from(given.2));
            canvas.write(x, y, own.x + own.columns - x, &text.text, dim(ink), false);
        }
    }
}
