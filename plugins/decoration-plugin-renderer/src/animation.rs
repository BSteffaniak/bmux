//! Colour pulses the attach client runs by itself.
//!
//! A decoration view pushes its client the pulses of its scene's paint commands
//! ([`SceneAnimations`], `bmux.scene/scene-animations`) whenever they change. The client relays
//! them onto its presentation bus ([`relay_scene_animations_on`]) beside the scene replica, and
//! the renderer recolours the pulsing commands frame by frame on its own clock
//! ([`pulsed_surface`]), so a breathing border needs no scene from the server per frame. Frames
//! are quantized ([`frame_step`]): the renderer's output changes only once a step, and the host
//! asks again when the next step begins (`AttachRenderExtension::next_frame_at`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bmux_plugin::PluginEventKind;
use bmux_scene_protocol::scene_animations_v1::{ColorPulse, PaintPulse, SceneAnimations};
use bmux_scene_protocol::scene_protocol::{Color, PaintCommand, Style, SurfaceDecoration};
use switchy_uuid::Uuid;

/// The kind of the attach client's [`RelayedAnimations`] state on its presentation bus.
pub const ANIMATIONS_STATE_KIND: PluginEventKind =
    PluginEventKind::from_static("bmux.decoration.renderer/scene-animations");

/// Steps a breath is drawn in, at most.
const STEPS_PER_PERIOD: u32 = 30;
/// The shortest step: no pulse is drawn more often than this.
const MIN_STEP: Duration = Duration::from_millis(33);

/// The pulses of the scene the attach client holds, by surface.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RelayedAnimations {
    pub surfaces: BTreeMap<Uuid, Arc<[PaintPulse]>>,
}

impl bmux_plugin::EventPayload for RelayedAnimations {
    // Bump the version when the fields change.
    const SCHEMA: &'static str = "bmux.decoration.renderer/scene-animations@1";
}

impl RelayedAnimations {
    /// The relayed form of pushed animations; surfaces without pulses are left out.
    #[must_use]
    pub fn from_pushed(animations: SceneAnimations) -> Self {
        Self {
            surfaces: animations
                .surfaces
                .into_iter()
                .filter(|(_, pulses)| !pulses.is_empty())
                .map(|(id, pulses)| (id, pulses.into()))
                .collect(),
        }
    }

    /// How often these pulses change what is drawn: the shortest step of any that moves, or
    /// `None` when none does.
    #[must_use]
    pub fn frame_step(&self) -> Option<Duration> {
        self.surfaces
            .values()
            .flat_map(|pulses| pulses.iter())
            .filter_map(|pulse| frame_step(&pulse.pulse))
            .min()
    }
}

/// Relay pushed animations to the renderers on `bus`.
pub fn relay_scene_animations_on(bus: &bmux_plugin::EventBus, animations: SceneAnimations) {
    publish(bus, RelayedAnimations::from_pushed(animations));
}

/// Forget the animations held on `bus` (a reconnecting client: the new connection pushes its
/// own).
pub fn forget_relayed_animations_on(bus: &bmux_plugin::EventBus) {
    publish(bus, RelayedAnimations::default());
}

fn publish(bus: &bmux_plugin::EventBus, animations: RelayedAnimations) {
    // Renderers subscribed to the channel keep it: replace its value, never the channel.
    if bus
        .subscribe_state::<RelayedAnimations>(&ANIMATIONS_STATE_KIND)
        .is_err()
    {
        let _ = bus.register_state_channel(ANIMATIONS_STATE_KIND, animations);
        return;
    }
    let _ = bus.publish_state(&ANIMATIONS_STATE_KIND, animations);
}

/// How often `pulse` changes what is drawn, or `None` when it never does.
#[must_use]
pub fn frame_step(pulse: &ColorPulse) -> Option<Duration> {
    if pulse.period_ms == 0 || (pulse.min_permille == pulse.max_permille && pulse.crest.is_none()) {
        return None;
    }
    Some((Duration::from_millis(u64::from(pulse.period_ms)) / STEPS_PER_PERIOD).max(MIN_STEP))
}

/// Where in its breath `pulse` is `elapsed` into it: 0 at the trough, 1 at the crest.
fn breath(pulse: &ColorPulse, elapsed: Duration) -> f64 {
    let period = u128::from(pulse.period_ms.max(1));
    #[allow(clippy::cast_precision_loss)] // Below one period: exact enough to draw.
    let phase = (elapsed.as_millis() % period) as f64 / period as f64;
    0.5 + 0.5 * libm::sin(phase * std::f64::consts::TAU)
}

/// `color` (RGB only) blended toward `crest` by `toward` and scaled by `scale`.
fn pulsed_color(color: &Color, crest: Option<&Color>, toward: f64, scale: f64) -> Color {
    let Color::Rgb { r, g, b } = color else {
        return color.clone();
    };
    let (cr, cg, cb) = match crest {
        Some(Color::Rgb { r, g, b }) => (*r, *g, *b),
        _ => (*r, *g, *b),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to a channel.
    let channel = |from: u8, to: u8| {
        let blended = f64::from(from) + (f64::from(to) - f64::from(from)) * toward;
        (blended * scale).round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb {
        r: channel(*r, cr),
        g: channel(*g, cg),
        b: channel(*b, cb),
    }
}

fn pulse_style(style: &mut Style, pulse: &ColorPulse, elapsed: Duration) {
    let t = breath(pulse, elapsed);
    let min = f64::from(pulse.min_permille) / 1000.0;
    let max = f64::from(pulse.max_permille) / 1000.0;
    let scale = min + (max - min) * t;
    if let Some(fg) = &style.fg {
        style.fg = Some(pulsed_color(fg, pulse.crest.as_ref(), t, scale));
    }
    if let Some(bg) = &style.bg {
        style.bg = Some(pulsed_color(bg, None, t, scale));
    }
}

fn pulse_command(command: &mut PaintCommand, pulse: &ColorPulse, elapsed: Duration) {
    match command {
        PaintCommand::Text { style, .. }
        | PaintCommand::FilledRect { style, .. }
        | PaintCommand::BoxBorder { style, .. }
        | PaintCommand::SemanticBorder { style, .. } => pulse_style(style, pulse, elapsed),
        PaintCommand::GradientRun {
            from_style,
            to_style,
            ..
        } => {
            pulse_style(from_style, pulse, elapsed);
            pulse_style(to_style, pulse, elapsed);
        }
        PaintCommand::CellGrid { cells, .. } => {
            for cell in cells {
                pulse_style(&mut cell.style, pulse, elapsed);
            }
        }
    }
}

/// `surface` as its `pulses` draw it `elapsed` into their breath.
#[must_use]
pub fn pulsed_surface(
    surface: &SurfaceDecoration,
    pulses: &[PaintPulse],
    elapsed: Duration,
) -> SurfaceDecoration {
    let mut surface = surface.clone();
    for pulse in pulses {
        let commands = if pulse.before_content {
            &mut surface.before_content_paint_commands
        } else {
            &mut surface.paint_commands
        };
        if let Some(command) = usize::try_from(pulse.index)
            .ok()
            .and_then(|index| commands.get_mut(index))
        {
            pulse_command(command, &pulse.pulse, elapsed);
        }
    }
    surface
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_scene_protocol::scene_protocol::{BorderGlyphs, Rect};

    fn style(fg: Color) -> Style {
        Style {
            fg: Some(fg),
            bg: None,
            bold: true,
            underline: false,
            italic: false,
            reverse: false,
            dim: false,
            blink: false,
            strikethrough: false,
        }
    }

    fn border_surface(fg: Color) -> SurfaceDecoration {
        let rect = Rect {
            x: 0,
            y: 0,
            w: 4,
            h: 3,
        };
        SurfaceDecoration {
            surface_id: Uuid::from_u128(1),
            rect: rect.clone(),
            content_rect: rect.clone(),
            before_content_paint_commands: Vec::new(),
            paint_commands: vec![PaintCommand::BoxBorder {
                rect,
                z: 0,
                glyphs: BorderGlyphs::Thick,
                style: style(fg),
            }],
            interactive_regions: Vec::new(),
        }
    }

    fn fg(surface: &SurfaceDecoration) -> Color {
        match &surface.paint_commands[0] {
            PaintCommand::BoxBorder { style, .. } => style.fg.clone().expect("fg"),
            _ => unreachable!(),
        }
    }

    fn pulse(min: u16, max: u16, crest: Option<Color>) -> PaintPulse {
        PaintPulse {
            before_content: false,
            index: 0,
            pulse: ColorPulse {
                period_ms: 2000,
                min_permille: min,
                max_permille: max,
                crest,
            },
        }
    }

    /// A pulse scales its command's colour between its trough and crest brightness along a
    /// sine of its period, as the pulse script drew it on the server.
    #[test]
    fn a_pulse_breathes_its_commands_brightness() {
        let surface = border_surface(Color::Rgb {
            r: 255,
            g: 75,
            b: 35,
        });
        let pulses = [pulse(600, 1000, None)];
        let at = |ms| {
            fg(&pulsed_surface(
                &surface,
                &pulses,
                Duration::from_millis(ms),
            ))
        };
        assert_eq!(
            at(500),
            Color::Rgb {
                r: 255,
                g: 75,
                b: 35
            },
            "crest"
        );
        assert_eq!(
            at(1500),
            Color::Rgb {
                r: 153,
                g: 45,
                b: 21
            },
            "trough"
        );
        assert_eq!(at(2500), at(500), "periodic");
        assert_eq!(
            at(0),
            Color::Rgb {
                r: 204,
                g: 60,
                b: 28
            },
            "halfway"
        );
    }

    /// A crest colour blends the foreground toward it; non-RGB colours and commands without a
    /// pulse are left alone.
    #[test]
    fn a_crest_blends_toward_its_colour_and_other_colours_stay() {
        let surface = border_surface(Color::Rgb {
            r: 57,
            g: 255,
            b: 20,
        });
        let pulses = [pulse(
            1000,
            1000,
            Some(Color::Rgb {
                r: 0,
                g: 255,
                b: 200,
            }),
        )];
        assert_eq!(
            fg(&pulsed_surface(
                &surface,
                &pulses,
                Duration::from_millis(500)
            )),
            Color::Rgb {
                r: 0,
                g: 255,
                b: 200
            }
        );
        assert_eq!(
            fg(&pulsed_surface(
                &surface,
                &pulses,
                Duration::from_millis(1500)
            )),
            Color::Rgb {
                r: 57,
                g: 255,
                b: 20
            }
        );
        let indexed = border_surface(Color::Indexed { index: 3 });
        assert_eq!(
            fg(&pulsed_surface(
                &indexed,
                &pulses,
                Duration::from_millis(500)
            )),
            Color::Indexed { index: 3 }
        );
        let out_of_range = [PaintPulse {
            index: 7,
            ..pulses[0].clone()
        }];
        assert_eq!(
            pulsed_surface(&surface, &out_of_range, Duration::from_millis(500)),
            surface
        );
    }

    /// A pulse that never changes what is drawn needs no frames; others are drawn in steps.
    #[test]
    fn frames_are_stepped_only_for_pulses_that_move() {
        assert_eq!(frame_step(&pulse(1000, 1000, None).pulse), None);
        assert_eq!(
            frame_step(&pulse(600, 1000, None).pulse),
            Some(Duration::from_nanos(66_666_666))
        );
        let fast = ColorPulse {
            period_ms: 100,
            ..pulse(600, 1000, None).pulse
        };
        assert_eq!(frame_step(&fast), Some(MIN_STEP));
    }
}
