//! A color picker: hue, chroma and lightness, and the color as text.
//!
//! The three are OKLCH's, so turning the hue changes neither how bright nor how strong the
//! color looks. The picker remembers them itself: a gray has no hue and black no chroma, and
//! passing through one must not lose what was set before.

use bmux_color::{Oklch, Rgb};
use bmux_plugin::ExtensionRect as Rect;

use crate::paint::{Paint, Placed, on};
use crate::palette::Palette;
use crate::slider;

/// More than any color that a screen shows has.
const MOST_CHROMA: f64 = 0.33;
/// Cells of a slider's name.
const NAME: u16 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    Hue,
    Chroma,
    Lightness,
}

impl Part {
    pub const ALL: [Self; 3] = [Self::Hue, Self::Chroma, Self::Lightness];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hue => "Hue",
            Self::Chroma => "Color",
            Self::Lightness => "Light",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picker {
    hue: f64,
    chroma: f64,
    light: f64,
    color: Rgb,
}

impl Picker {
    #[must_use]
    pub fn new(color: Rgb) -> Self {
        let lch = Oklch::from_rgb(color);
        Self {
            hue: lch.h.rem_euclid(360.0) / 360.0,
            chroma: (lch.c / MOST_CHROMA).clamp(0.0, 1.0),
            light: lch.l.clamp(0.0, 1.0),
            color,
        }
    }

    #[must_use]
    pub const fn color(&self) -> Rgb {
        self.color
    }

    /// Take `color`, keeping the hue when it has none.
    pub fn set_color(&mut self, color: Rgb) {
        let hue = self.hue;
        *self = Self::new(color);
        if self.chroma < 0.01 {
            self.hue = hue;
        }
    }

    /// Where the slider of `part` is, from 0 to 1.
    #[must_use]
    pub const fn value(&self, part: Part) -> f64 {
        match part {
            Part::Hue => self.hue,
            Part::Chroma => self.chroma,
            Part::Lightness => self.light,
        }
    }

    /// The color with the slider of `part` at `value`.
    fn with(&self, part: Part, value: f64) -> Rgb {
        let pick = |own: Part, now: f64| if own == part { value } else { now };
        let hue = pick(Part::Hue, self.hue);
        let chroma = pick(Part::Chroma, self.chroma);
        let light = pick(Part::Lightness, self.light);
        Oklch::new(light, chroma * MOST_CHROMA, hue * 360.0).to_rgb()
    }

    pub fn set(&mut self, part: Part, value: f64) {
        let value = value.clamp(0.0, 1.0);
        self.color = self.with(part, value);
        match part {
            Part::Hue => self.hue = value,
            Part::Chroma => self.chroma = value,
            Part::Lightness => self.light = value,
        }
    }

    /// Move the slider of `part` by `steps` hundredths. The hue goes round.
    pub fn turn(&mut self, part: Part, steps: i32) {
        let value = f64::from(steps).mul_add(0.01, self.value(part));
        let value = if part == Part::Hue {
            value.rem_euclid(1.0)
        } else {
            value
        };
        self.set(part, value);
    }

    /// The three sliders below each other in `at`, which has three rows or more; with room for
    /// it there is a free one between them. `focused` is the one the keys move. Returns the
    /// rows taken.
    pub fn draw<Msg: Clone + 'static>(
        &self,
        focused: Option<Part>,
        look: &Palette,
        (at, under): (Rect, Rgb),
        set: fn(Part, f64) -> Msg,
        turn: fn(Part, i16) -> Msg,
        parts: &mut Placed<Msg>,
    ) -> u16 {
        let apart = if at.h >= 5 { 2 } else { 1 };
        let mut y = 0;
        for part in Part::ALL {
            if y >= at.h || at.w <= NAME + 8 {
                break;
            }
            let chosen = focused == Some(part);
            let color = if chosen { look.accent } else { look.muted };
            let mut out = Paint::new();
            let style = on(color, under);
            out.text(0, 0, part.name(), if chosen { style.bold() } else { style });
            let cells = at.w - NAME - 5;
            let value = self.value(part);
            slider::track(&mut out, (NAME, 0), cells, value, |value| {
                // A gray's hue slider would be gray all over, and say nothing.
                if part == Part::Hue && self.chroma < 0.12 {
                    Oklch::new(self.light.clamp(0.35, 0.85), 0.12, value * 360.0).to_rgb()
                } else {
                    self.with(part, value)
                }
            });
            let shown = if part == Part::Hue {
                format!("{:.0}°", value * 360.0)
            } else {
                format!("{:.0}%", value * 100.0)
            };
            out.text_before(at.w, 0, &shown, on(look.muted, under));
            parts.push((Rect::new(at.x, at.y + y, at.w, 1), out.done()));
            let track = Rect::new(at.x + NAME, at.y + y, cells, 1);
            let input = slider::input(
                &format!("picker-{}", part.name()),
                track,
                move |value| set(part, value),
                move |by| turn(part, by),
            );
            parts.push((track, input));
            y += apart;
        }
        y.saturating_sub(apart - 1)
    }
}

/// How well text can be read, by its contrast: a word for it and whether that is enough.
#[must_use]
pub fn readability(ratio: f64) -> (&'static str, bool) {
    if ratio >= 7.0 {
        ("very clear", true)
    } else if ratio >= 4.5 {
        ("clear", true)
    } else if ratio >= 3.0 {
        ("weak", false)
    } else {
        ("hard to read", false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: Rgb, b: Rgb) -> bool {
        let far = |a: u8, b: u8| a.abs_diff(b) > 2;
        !(far(a.r, b.r) || far(a.g, b.g) || far(a.b, b.b))
    }

    #[test]
    fn a_color_comes_back_as_it_was() {
        for hex in ["#ff00aa", "#00ffff", "#0a001a", "#ffffff", "#808080"] {
            let color = Rgb::from_hex(hex).unwrap();
            let mut picker = Picker::new(color);
            assert_eq!(picker.color(), color);
            picker.set(Part::Hue, picker.value(Part::Hue));
            assert!(near(picker.color(), color), "{hex}: {}", picker.color());
        }
    }

    #[test]
    fn passing_through_black_keeps_the_hue_and_the_chroma() {
        let color = Rgb::from_hex("#c04080").unwrap();
        let mut picker = Picker::new(color);
        let light = picker.value(Part::Lightness);
        picker.set(Part::Lightness, 0.0);
        assert_eq!(picker.color(), Rgb::BLACK);
        picker.set(Part::Lightness, light);
        assert!(near(picker.color(), color));
        let hue = picker.value(Part::Hue);
        picker.set_color(Rgb::WHITE);
        assert!((picker.value(Part::Hue) - hue).abs() < f64::EPSILON);
    }

    #[test]
    fn the_hue_goes_round_and_the_others_stop() {
        let mut picker = Picker::new(Rgb::from_hex("#c04080").unwrap());
        picker.set(Part::Hue, 0.99);
        picker.turn(Part::Hue, 3);
        assert!((picker.value(Part::Hue) - 0.02).abs() < 1.0e-9);
        picker.turn(Part::Lightness, 500);
        assert_eq!(picker.color(), Rgb::WHITE);
        assert_eq!(readability(8.0), ("very clear", true));
        assert_eq!(readability(2.0), ("hard to read", false));
    }
}
