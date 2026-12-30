//! What can be turned: a parameter is one knob, or one for each part of a color or a vector.

use bmux_color::Rgb;
use bmux_shaders_plugin_api::shaders_types::{Parameter, ParameterKind};

/// A part of a parameter that one slider moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Whole,
    Hue,
    Saturation,
    Brightness,
    /// Of a vector.
    Axis(usize),
}

impl Part {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Whole => "",
            Self::Hue => "hue",
            Self::Saturation => "saturation",
            Self::Brightness => "brightness",
            Self::Axis(0) => "x",
            Self::Axis(1) => "y",
            Self::Axis(2) => "z",
            Self::Axis(_) => "w",
        }
    }
}

/// The sliders below a parameter's own row.
pub const fn parts(kind: ParameterKind) -> &'static [Part] {
    match kind {
        ParameterKind::Color => &[Part::Hue, Part::Saturation, Part::Brightness],
        ParameterKind::Vec2 => &[Part::Axis(0), Part::Axis(1)],
        ParameterKind::Vec3 => &[Part::Axis(0), Part::Axis(1), Part::Axis(2)],
        ParameterKind::Vec4 => &[Part::Axis(0), Part::Axis(1), Part::Axis(2), Part::Axis(3)],
        ParameterKind::Float | ParameterKind::Int | ParameterKind::Bool | ParameterKind::Choice => {
            &[]
        }
    }
}

/// Hue in turns, saturation and value, each from 0 to 1.
fn to_hsv([red, green, blue]: [f64; 3]) -> [f64; 3] {
    let most = red.max(green).max(blue);
    let spread = most - red.min(green).min(blue);
    if spread <= 0.0 {
        return [0.0, 0.0, most];
    }
    let sixths = if most <= red {
        ((green - blue) / spread).rem_euclid(6.0)
    } else if most <= green {
        (blue - red) / spread + 2.0
    } else {
        (red - green) / spread + 4.0
    };
    [sixths / 6.0, spread / most, most]
}

fn from_hsv([hue, saturation, value]: [f64; 3]) -> [f64; 3] {
    [5.0, 3.0, 1.0].map(|offset: f64| {
        let k = hue.mul_add(6.0, offset).rem_euclid(6.0);
        (value * saturation).mul_add(-k.min(4.0 - k).clamp(0.0, 1.0), value)
    })
}

/// A color as `#rrggbb`, and whatever follows it for its opacity.
fn color(value: &str) -> Option<(Rgb, &str)> {
    let digits = value.strip_prefix('#')?;
    let solid = if digits.len() == 8 && digits.is_ascii() {
        6
    } else {
        digits.len()
    };
    let color = Rgb::from_hex(&value[..=solid]).ok()?;
    Some((color, &digits[solid..]))
}

pub fn swatch(value: &str) -> Option<Rgb> {
    color(value).map(|(color, _)| color)
}

fn axes(value: &str) -> Option<Vec<f64>> {
    value
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|part| part.trim().parse().ok())
        .collect()
}

/// Where the slider of `part` stands, from 0 to 1; `None` for what has no slider.
pub fn fraction(parameter: &Parameter, value: &str, part: Part) -> Option<f64> {
    let within = |value: f64| {
        let span = parameter.max - parameter.min;
        if span > 0.0 {
            ((value - parameter.min) / span).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    match (parameter.kind, part) {
        (ParameterKind::Float | ParameterKind::Int, Part::Whole) => value.parse().ok().map(within),
        (ParameterKind::Color, Part::Hue | Part::Saturation | Part::Brightness) => {
            let [hue, saturation, bright] = to_hsv(color(value)?.0.to_unit());
            Some(match part {
                Part::Hue => hue,
                Part::Saturation => saturation,
                _ => bright,
            })
        }
        (_, Part::Axis(axis)) => axes(value)?.get(axis).copied().map(within),
        _ => None,
    }
}

/// The value with the slider of `part` at `fraction`.
pub fn at(parameter: &Parameter, value: &str, part: Part, fraction: f64) -> Option<String> {
    let fraction = fraction.clamp(0.0, 1.0);
    let within = || {
        let exact = (parameter.max - parameter.min).mul_add(fraction, parameter.min);
        round(exact, parameter)
    };
    match (parameter.kind, part) {
        (ParameterKind::Float | ParameterKind::Int, Part::Whole) => Some(within()),
        (ParameterKind::Color, Part::Hue | Part::Saturation | Part::Brightness) => {
            let (old, opacity) = color(value)?;
            let mut hsv = to_hsv(old.to_unit());
            match part {
                // A whole turn is no turn.
                Part::Hue => hsv[0] = fraction.min(0.999),
                Part::Saturation => hsv[1] = fraction,
                _ => hsv[2] = fraction,
            }
            Some(format!(
                "{}{opacity}",
                Rgb::from_unit(from_hsv(hsv)).to_hex()
            ))
        }
        (_, Part::Axis(axis)) => {
            let mut parts = axes(value)?;
            *parts.get_mut(axis)? = within().parse().ok()?;
            let parts: Vec<String> = parts.iter().map(ToString::to_string).collect();
            Some(format!("[{}]", parts.join(", ")))
        }
        _ => None,
    }
}

/// `value` on a step, without the digits that binary fractions add.
fn round(value: f64, parameter: &Parameter) -> String {
    let step = if parameter.kind == ParameterKind::Int {
        parameter.step.max(1.0)
    } else if parameter.step > 0.0 {
        parameter.step
    } else {
        (parameter.max - parameter.min).abs() / 1_000.0
    };
    if step <= 0.0 {
        return value.to_string();
    }
    let on_step = ((value - parameter.min) / step)
        .round()
        .mul_add(step, parameter.min)
        .clamp(parameter.min, parameter.max.max(parameter.min));
    if parameter.kind == ParameterKind::Int {
        return format!("{on_step:.0}");
    }
    let mut text = format!("{on_step:.5}");
    text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    if text == "-0" { "0".to_owned() } else { text }
}

/// The value `steps` further. Booleans and choices go round.
pub fn step(parameter: &Parameter, value: &str, part: Part, steps: i32) -> Option<String> {
    match parameter.kind {
        ParameterKind::Bool => Some((value != "true").to_string()),
        ParameterKind::Choice => {
            let count = i32::try_from(parameter.choices.len())
                .ok()
                .filter(|count| *count > 0)?;
            let now = parameter
                .choices
                .iter()
                .position(|choice| choice == value)
                .and_then(|now| i32::try_from(now).ok())
                .unwrap_or(0);
            let next = usize::try_from((now + steps).rem_euclid(count)).ok()?;
            parameter.choices.get(next).cloned()
        }
        ParameterKind::Color => {
            let now = fraction(parameter, value, part)?;
            at(parameter, value, part, now + f64::from(steps) / 100.0)
        }
        _ => {
            let span = parameter.max - parameter.min;
            if span <= 0.0 {
                return None;
            }
            let step = if parameter.step > 0.0 {
                parameter.step
            } else {
                span / 100.0
            };
            let now = fraction(parameter, value, part)?;
            at(parameter, value, part, now + f64::from(steps) * step / span)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameter(kind: ParameterKind, min: f64, max: f64, step: f64) -> Parameter {
        Parameter {
            kind,
            min,
            max,
            step,
            choices: vec!["none".into(), "grille".into(), "slot".into()],
            ..Parameter::default()
        }
    }

    #[test]
    fn numbers_keep_to_their_steps_and_range() {
        let float = parameter(ParameterKind::Float, 0.0, 0.5, 0.01);
        assert_eq!(at(&float, "0", Part::Whole, 0.33), Some("0.17".into()));
        assert_eq!(step(&float, "0.29", Part::Whole, 1), Some("0.3".into()));
        assert_eq!(step(&float, "0.5", Part::Whole, 10), Some("0.5".into()));
        assert_eq!(step(&float, "0.01", Part::Whole, -10), Some("0".into()));
        let int = parameter(ParameterKind::Int, -4.0, 4.0, 1.0);
        assert_eq!(at(&int, "0", Part::Whole, 0.5), Some("0".into()));
        assert_eq!(step(&int, "-4", Part::Whole, 1), Some("-3".into()));
        let vector = parameter(ParameterKind::Vec2, -1.0, 1.0, 0.0);
        let moved = at(&vector, "[0.25, -0.5]", Part::Axis(1), 1.0);
        assert_eq!(moved, Some("[0.25, 1]".into()));
        assert_eq!(fraction(&vector, "[0, 0.5]", Part::Axis(1)), Some(0.75));
        assert_eq!(fraction(&vector, "nonsense", Part::Axis(1)), None);
    }

    #[test]
    fn switches_and_choices_go_round() {
        let switch = parameter(ParameterKind::Bool, 0.0, 0.0, 0.0);
        assert_eq!(step(&switch, "true", Part::Whole, 1), Some("false".into()));
        let choice = parameter(ParameterKind::Choice, 0.0, 0.0, 0.0);
        assert_eq!(step(&choice, "slot", Part::Whole, 1), Some("none".into()));
        assert_eq!(step(&choice, "none", Part::Whole, -1), Some("slot".into()));
        assert_eq!(fraction(&choice, "slot", Part::Whole), None);
    }

    #[test]
    fn colors_turn_and_keep_their_opacity() {
        let color = parameter(ParameterKind::Color, 0.0, 1.0, 0.0);
        for (hex, hue) in [
            ("#ff0000", 0.0),
            ("#00ff00", 1.0 / 3.0),
            ("#0000ff", 2.0 / 3.0),
        ] {
            let found = fraction(&color, hex, Part::Hue).unwrap();
            assert!((found - hue).abs() < 1.0e-9, "{hex}: {found}");
            let hsv = to_hsv(Rgb::from_hex(hex).unwrap().to_unit());
            assert_eq!(Rgb::from_unit(from_hsv(hsv)).to_hex(), hex);
        }
        assert_eq!(
            at(&color, "#ffb00080", Part::Saturation, 0.0),
            Some("#ffffff80".into())
        );
        assert_eq!(
            at(&color, "#ffb000", Part::Brightness, 0.0),
            Some("#000000".into())
        );
        assert_eq!(swatch("#fb0"), Some(Rgb::new(0xff, 0xbb, 0)));
        assert_eq!(swatch("red"), None);
    }
}
