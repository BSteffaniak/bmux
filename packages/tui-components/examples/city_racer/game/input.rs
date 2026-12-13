//! Held keys and smoothed controls.
//!
//! A racing game needs to know which keys are *held*, but a terminal reports key events. Two
//! cases:
//!
//! - **Release events available** (the kitty keyboard protocol with event types): the key is
//!   held from its press to its release. `bmux_tui::terminal_io::TerminalGuard` already asks
//!   the terminal for event types (`REPORT_EVENT_TYPES`), and the raw reader decodes them:
//!   presses arrive as `RawInputPacket::Event(Event::Key(..))`, repeats and releases as
//!   `RawInputPacket::Key { stroke, kind }` with `KeyEventKind::Repeat` / `Release`.
//!   The runtime's ordinary event stream (`bmux_tui_runtime::TerminalInput`, which the
//!   showcases' `run.rs` uses) converts packets with `RawInputPacket::into_event`, which turns
//!   repeats into key presses and **drops releases**. An app that wants releases must own the
//!   raw packets instead: `ManagedTerminalInput::start_raw_packets` (Unix) yields every
//!   `RawInputPacket`, and the app maps `Event(Key)` to [`KeyPhase::Press`],
//!   `Key { kind: Repeat }` to [`KeyPhase::Repeat`] and `Key { kind: Release }` to
//!   [`KeyPhase::Release`] (forwarding other events to its usual handler).
//! - **No release events** (legacy terminals): each press (and each auto-repeat, which arrives
//!   as another press) keeps the key held for a short window. The first press holds longer,
//!   covering the operating system's delay before auto-repeat starts; later ones hold just
//!   longer than the repeat interval. The key counts as released when the window lapses.
//!
//! [`HeldKeys`] starts in the legacy mode and switches to release tracking for good the first
//! time it sees a release. Time is measured in simulation ticks, so input replays exactly.
//! In exact mode a key stays held until its release arrives, so a release the terminal never
//! delivers (focus moved to another window or pane mid-press) would leave it stuck: the front
//! end must call [`HeldKeys::release_all`] (through [`InputState::release_all`]) when it sees
//! focus loss (`Event::Focus(FocusEvent::Lost)`), when it pauses, and when it suspends.
//! [`InputState`] turns held keys into analog [`Controls`]: steering and pedals ramp toward
//! their targets instead of jumping, and holding the brake at a standstill selects reverse.

use super::car::Controls;
use super::math::approach;

/// A driving control a key is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Control {
    /// Accelerate.
    Throttle,
    /// Brake (and reverse from a standstill).
    Brake,
    /// Steer left.
    Left,
    /// Steer right.
    Right,
    /// Handbrake.
    Handbrake,
}

impl Control {
    /// Every control.
    pub const ALL: [Self; 5] = [
        Self::Throttle,
        Self::Brake,
        Self::Left,
        Self::Right,
        Self::Handbrake,
    ];

    const fn index(self) -> usize {
        match self {
            Self::Throttle => 0,
            Self::Brake => 1,
            Self::Left => 2,
            Self::Right => 3,
            Self::Handbrake => 4,
        }
    }
}

/// What happened to a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPhase {
    /// Pressed (or, without release events, auto-repeated).
    Press,
    /// Auto-repeat reported as such.
    Repeat,
    /// Released.
    Release,
}

/// How long legacy presses hold a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyHold {
    /// Ticks a first press holds (covers the delay before auto-repeat).
    pub first: u64,
    /// Ticks each repeat extends the hold.
    pub repeat: u64,
}

impl Default for LegacyHold {
    fn default() -> Self {
        // 550 ms covers common 500 ms repeat delays; 100 ms covers 30 to 90 ms repeat rates.
        Self {
            first: 33,
            repeat: 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct KeyHold {
    down: bool,
    until: u64,
}

/// Which controls are held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldKeys {
    releases: bool,
    hold: LegacyHold,
    keys: [KeyHold; 5],
}

impl HeldKeys {
    /// Legacy holds of `hold` until a release event is seen.
    pub fn new(hold: LegacyHold) -> Self {
        Self {
            releases: false,
            hold,
            keys: [KeyHold::default(); 5],
        }
    }

    /// Whether release events have been seen (so holds are exact).
    pub const fn tracks_releases(&self) -> bool {
        self.releases
    }

    /// Switch to exact holds for good: the terminal reports releases (one arrived for a key
    /// that is not a driving control, such as the Enter that started the race).
    pub const fn expect_releases(&mut self) {
        self.releases = true;
    }

    /// Record `phase` for `control` at `tick`.
    pub fn key(&mut self, control: Control, phase: KeyPhase, tick: u64) {
        let was_held = self.is_held(control, tick);
        let key = &mut self.keys[control.index()];
        match phase {
            KeyPhase::Release => {
                self.releases = true;
                key.down = false;
                key.until = 0;
            }
            KeyPhase::Press | KeyPhase::Repeat => {
                key.down = true;
                let extra = if phase == KeyPhase::Press && !was_held {
                    self.hold.first
                } else {
                    self.hold.repeat
                };
                key.until = key.until.max(tick + extra);
            }
        }
    }

    /// Whether `control` is held at `tick`.
    pub const fn is_held(&self, control: Control, tick: u64) -> bool {
        let key = &self.keys[control.index()];
        if self.releases {
            key.down
        } else {
            key.down && tick < key.until
        }
    }

    /// Release everything. Call it on focus loss, pause and suspend: in exact mode a key is
    /// held until its release arrives, and a release sent while unfocused never does.
    pub fn release_all(&mut self) {
        self.keys = [KeyHold::default(); 5];
    }
}

impl Default for HeldKeys {
    fn default() -> Self {
        Self::new(LegacyHold::default())
    }
}

/// Ramp rates for analog controls (per second).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Smoothing {
    /// Steering toward a held direction.
    pub steer: f64,
    /// Steering back to centre.
    pub steer_return: f64,
    /// Pedals pressing.
    pub pedal: f64,
    /// Pedals releasing.
    pub pedal_release: f64,
    /// Forward speed (m/s) under which a held brake selects reverse.
    pub reverse_below: f64,
}

impl Default for Smoothing {
    fn default() -> Self {
        Self {
            steer: 3.5,
            steer_return: 6.0,
            pedal: 5.0,
            pedal_release: 8.0,
            reverse_below: 0.8,
        }
    }
}

/// Held keys turned into smoothed controls.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InputState {
    /// The keys.
    pub held: HeldKeys,
    /// Ramp rates.
    pub smoothing: Smoothing,
    steer: f64,
    throttle: f64,
    brake: f64,
    reversing: bool,
}

impl InputState {
    /// Fresh input with `hold` for legacy terminals and default smoothing.
    pub fn new(hold: LegacyHold) -> Self {
        Self {
            held: HeldKeys::new(hold),
            ..Self::default()
        }
    }

    /// Record a key event.
    pub fn key(&mut self, control: Control, phase: KeyPhase, tick: u64) {
        self.held.key(control, phase, tick);
    }

    /// The terminal reports releases; see [`HeldKeys::expect_releases`].
    pub const fn expect_releases(&mut self) {
        self.held.expect_releases();
    }

    /// Release every key (focus loss, pause, suspend); see [`HeldKeys::release_all`]. The
    /// pedals and steering then ramp back as usual.
    pub fn release_all(&mut self) {
        self.held.release_all();
        self.reversing = false;
    }

    /// The controls for the step at `tick` of length `dt`, for a car moving forward at
    /// `forward_speed`.
    pub fn controls(&mut self, tick: u64, dt: f64, forward_speed: f64) -> Controls {
        let held = |control| self.held.is_held(control, tick);
        let (throttle_key, brake_key) = (held(Control::Throttle), held(Control::Brake));
        let steer_target = match (held(Control::Left), held(Control::Right)) {
            (true, false) => 1.0,
            (false, true) => -1.0,
            _ => 0.0,
        };
        let handbrake = held(Control::Handbrake);

        // Reverse: brake held from (near) standstill; ends when the brake is let go or the
        // throttle pressed.
        if brake_key && !throttle_key && forward_speed < self.smoothing.reverse_below {
            self.reversing = true;
        }
        if !brake_key || throttle_key {
            self.reversing = false;
        }
        let (throttle_target, brake_target) = if self.reversing {
            (1.0, 0.0)
        } else {
            (
                f64::from(u8::from(throttle_key)),
                f64::from(u8::from(brake_key)),
            )
        };

        let rate = if steer_target == 0.0 || steer_target * self.steer < 0.0 {
            self.smoothing.steer_return
        } else {
            self.smoothing.steer
        };
        self.steer = approach(self.steer, steer_target, rate * dt);
        let pedal = |current: f64, target: f64, smoothing: &Smoothing| {
            let rate = if target > current {
                smoothing.pedal
            } else {
                smoothing.pedal_release
            };
            approach(current, target, rate * dt)
        };
        self.throttle = pedal(self.throttle, throttle_target, &self.smoothing);
        self.brake = pedal(self.brake, brake_target, &self.smoothing);
        Controls {
            throttle: self.throttle,
            brake: self.brake,
            steer: self.steer,
            handbrake,
            reverse: self.reversing,
        }
    }
}
