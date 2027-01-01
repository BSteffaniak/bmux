//! The attach client's connection banner: one row saying the connection to
//! the server is degraded, lost, or stalled, shown until that is resolved
//! (unlike a status message, which expires).
//!
//! Every state is declared once in [`ConnectionBanner::spec`]: its severity
//! (which sets its colors) and the keys it answers. A banner with keys is
//! *modal*: while it shows, keys go to it, never to a pane. Only states with
//! nothing to send input to are modal (the connection is lost, or the view is
//! known not to match the server and is no longer resynced). Whoever types as
//! such a banner appears types on for a moment: a key that leaves the attach
//! client counts only when pressed on purpose ([`BannerPresses`]).
//!
//! The banner reaches the screen two ways: as an attach-local overlay surface
//! when a frame is rendered ([`super::local_presentation::publish_banner`]),
//! or painted straight over whatever the terminal shows ([`paint`]) when no
//! frame can be rendered (no layout, or no connection to fetch one with).

use bmux_plugin::RenderStyle;
use bmux_terminal::cursor::{MoveTo, RestorePosition, SavePosition};
use bmux_terminal::queue;
use bmux_terminal::style::{
    Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use std::io::{self, Write};
use std::time::Duration;
use switchy_async::time::Instant;

/// What the connection banner says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionBanner {
    /// Requests keep timing out; the connection is still up.
    Degraded,
    /// The connection was lost; attempt `attempt` reconnects in `next_in`
    /// (`None`: it is running now). `refused`: the last attempt reached the
    /// host, which refuses this device (revoked or never paired); attempts
    /// go on so pairing it again resumes the attachment.
    Reconnecting {
        attempt: u32,
        next_in: Option<Duration>,
        refused: bool,
    },
    /// The server refused to resync the view too many times in a row; no more
    /// are tried until the user asks.
    Stalled { reason: String },
    /// The server was stopped on purpose: the attachment ends in `ends_in`, unless one runs
    /// again by then.
    Stopped { ends_in: Duration },
    /// The connection came back, but the attached session no longer exists.
    Gone,
}

/// How serious a banner is; sets its colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerSeverity {
    Warning,
    Error,
}

impl BannerSeverity {
    /// Foreground and background palette indices, the toast stack's severity
    /// colors (yellow warning, red error) as a filled row.
    const fn palette(self) -> (u8, u8) {
        match self {
            Self::Warning => (0, 3),
            Self::Error => (15, 1),
        }
    }

    /// The overlay style of a banner of this severity.
    #[must_use]
    pub const fn style(self) -> RenderStyle {
        let (fg, bg) = self.palette();
        RenderStyle::new()
            .indexed_foreground(fg)
            .indexed_background(bg)
            .bold()
    }
}

/// What a key pressed while a modal banner shows does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerAction {
    /// Retry what stalled now.
    Retry,
    /// Leave the attach client.
    Quit,
    /// Leave the attach client without telling the server (it cannot be
    /// reached); the session keeps running there.
    DetachLocal,
}

/// One key a modal banner answers.
struct BannerKey {
    action: BannerAction,
    key: char,
    hint: &'static str,
}

const BANNER_KEYS: [BannerKey; 3] = [
    BannerKey {
        action: BannerAction::Retry,
        key: 'r',
        hint: "press r to retry",
    },
    BannerKey {
        action: BannerAction::Quit,
        key: 'q',
        hint: "q quit",
    },
    BannerKey {
        action: BannerAction::DetachLocal,
        key: 'd',
        hint: "d detach-local",
    },
];

/// How long a banner shows before a key can leave the attach client: what was
/// typed until then was meant for a pane.
pub const BANNER_SEEN: Duration = Duration::from_secs(1);

/// How long before and after a key that leaves the attach client nothing else
/// is typed: a letter within text, typed or pasted, is not such a key.
pub const PRESS_ALONE: Duration = Duration::from_millis(400);

/// A key that leaves the attach client counts at once when pressed (or
/// repeated) this often in a row: who does that wants out.
const PRESSES_IN_A_ROW: u32 = 3;

/// Which of the keys typed while a modal banner shows were pressed on purpose.
#[derive(Debug, Default)]
pub struct BannerPresses {
    /// Since when a modal banner shows.
    shown_at: Option<Instant>,
    /// When something was typed last.
    typed_at: Option<Instant>,
    /// The key that leaves which was typed last, first by itself and then as
    /// often in a row.
    leaving: Option<(BannerAction, u32)>,
    /// Something was typed that no banner answered.
    dropped: bool,
}

impl BannerPresses {
    /// Note whether a modal banner shows at `now`.
    pub fn showing(&mut self, modal: bool, now: Instant) {
        if modal {
            self.shown_at.get_or_insert(now);
        } else {
            *self = Self::default();
        }
    }

    /// Something was typed while `banner` shows: `key`, or what no banner
    /// answers (`None`: another key, a paste). Returns what to do at once; an
    /// action that leaves the attach client comes from [`Self::leaving`].
    pub fn typed(
        &mut self,
        banner: &ConnectionBanner,
        key: Option<char>,
        now: Instant,
    ) -> Option<BannerAction> {
        let alone = self
            .typed_at
            .replace(now)
            .is_none_or(|last| now.saturating_duration_since(last) >= PRESS_ALONE);
        let seen = self
            .shown_at
            .is_some_and(|shown| now.saturating_duration_since(shown) >= BANNER_SEEN);
        let before = self.leaving.take();
        let action = key.and_then(|key| banner.action_for(key));
        if action == Some(BannerAction::Retry) {
            return action;
        }
        self.leaving = match (action, before) {
            (Some(action), _) if alone => seen.then_some((action, 1)),
            (Some(action), Some((same, times))) if action == same => Some((action, times + 1)),
            _ => None,
        };
        self.dropped |= self.leaving.is_none();
        None
    }

    /// Waits until a key that leaves the attach client counts, and returns
    /// what it asked for; forever without one.
    pub async fn leaving(&self) -> BannerAction {
        match (self.leaving, self.typed_at) {
            (Some((action, 1)), Some(typed_at)) => {
                switchy_async::time::sleep_until(typed_at + PRESS_ALONE).await;
                action
            }
            (Some((action, times)), _) if times >= PRESSES_IN_A_ROW => action,
            _ => std::future::pending().await,
        }
    }

    /// Whether something was typed that neither a pane nor the banner got.
    #[must_use]
    pub const fn dropped(&self) -> bool {
        self.dropped
    }
}

/// How a banner state looks and which keys it answers.
struct BannerSpec {
    severity: BannerSeverity,
    actions: &'static [BannerAction],
}

impl ConnectionBanner {
    const fn spec(&self) -> BannerSpec {
        match self {
            Self::Degraded => BannerSpec {
                severity: BannerSeverity::Warning,
                actions: &[],
            },
            Self::Reconnecting { .. } => BannerSpec {
                severity: BannerSeverity::Error,
                actions: &[BannerAction::Quit, BannerAction::DetachLocal],
            },
            Self::Stopped { .. } => BannerSpec {
                severity: BannerSeverity::Warning,
                actions: &[BannerAction::Quit],
            },
            Self::Stalled { .. } => BannerSpec {
                severity: BannerSeverity::Error,
                actions: &[
                    BannerAction::Retry,
                    BannerAction::Quit,
                    BannerAction::DetachLocal,
                ],
            },
            Self::Gone => BannerSpec {
                severity: BannerSeverity::Error,
                actions: &[],
            },
        }
    }

    #[must_use]
    pub const fn severity(&self) -> BannerSeverity {
        self.spec().severity
    }

    /// Whether keys go to this banner instead of a pane while it shows.
    #[must_use]
    pub const fn modal(&self) -> bool {
        !self.spec().actions.is_empty()
    }

    /// What pressing `key` does while this banner shows: `None` for a key it
    /// does not answer (a modal banner drops it).
    #[must_use]
    pub fn action_for(&self, key: char) -> Option<BannerAction> {
        BANNER_KEYS
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.action)
            .filter(|action| self.spec().actions.contains(action))
    }

    /// The banner's text, with the hints for the keys it answers.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = match self {
            Self::Degraded => "server not responding — retrying…".to_owned(),
            Self::Reconnecting {
                attempt,
                next_in,
                refused,
            } => {
                let lead = if *refused {
                    "host refuses this device (pair it again)"
                } else {
                    "connection lost"
                };
                next_in.map_or_else(
                    || format!("{lead} — reconnecting (attempt {attempt}…)"),
                    |next_in| {
                        format!(
                            "{lead} — reconnecting (attempt {attempt}, next in {}s)",
                            next_in.as_millis().div_ceil(1000).max(1)
                        )
                    },
                )
            }
            Self::Stalled { reason } => format!("view out of sync with the server: {reason}"),
            Self::Stopped { ends_in } => format!(
                "{STOPPED_MESSAGE} — closing in {}s unless it runs again",
                ends_in.as_millis().div_ceil(1000)
            ),
            Self::Gone => GONE_MESSAGE.to_owned(),
        };
        for action in self.spec().actions {
            if let Some(entry) = BANNER_KEYS.iter().find(|entry| entry.action == *action) {
                text.push_str(" · ");
                text.push_str(entry.hint);
            }
        }
        text
    }
}

/// What the attach client says when it ends because the server was stopped on purpose.
pub const STOPPED_MESSAGE: &str = "bmux server was stopped";

/// What the attach client says when it ends because its session is gone.
pub const GONE_MESSAGE: &str = "tab no longer exists — attach ended";

/// `text` cut or padded to exactly `cols` cells (one per character: the
/// banner's own text is narrow). Controls are neutralized first: rows are
/// written straight to the terminal and may carry a host's words.
fn fit(text: &str, cols: u16) -> String {
    let cols = usize::from(cols);
    let mut row: String = bmux_cli_output::printable_line(text)
        .chars()
        .take(cols)
        .collect();
    let used = row.chars().count();
    row.extend(std::iter::repeat_n(' ', cols.saturating_sub(used)));
    row
}

/// The banner's text as one row of `cols` cells: what is painted, and what
/// the overlay surface draws.
#[must_use]
pub fn row_text(banner: &ConnectionBanner, cols: u16) -> String {
    fit(&format!(" {}", banner.text()), cols)
}

/// Draw `notice` over the top row of a frame of `cols` columns, in a banner's warning colors.
pub fn draw_notice(
    canvas: &mut bmux_attach_pipeline::canvas::Canvas<'_, '_, '_>,
    notice: &str,
    cols: u16,
) {
    canvas.ascii_run(
        0,
        0,
        fit(&format!(" {notice}"), cols).as_bytes(),
        bmux_plugin::render_paint::tui_style(BannerSeverity::Warning.style()),
    );
}

/// Paint `banner` on row `row` straight over what the terminal shows, leaving
/// the cursor where it was.
///
/// # Errors
/// Returns the terminal write failure.
pub fn paint(
    output: &mut dyn Write,
    banner: &ConnectionBanner,
    row: u16,
    cols: u16,
) -> io::Result<()> {
    paint_row(
        output,
        row,
        &row_text(banner, cols),
        Some(banner.severity().palette()),
    )
}

/// Paint `text` (already fitted to the row) on row `row` straight over what
/// the terminal shows, bold, in `palette` colors (default colors without),
/// leaving the cursor where it was.
///
/// # Errors
/// Returns the terminal write failure.
pub fn paint_row(
    output: &mut dyn Write,
    row: u16,
    text: &str,
    palette: Option<(u8, u8)>,
) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let mut output = output;
    queue!(
        &mut output,
        SavePosition,
        MoveTo(0, row),
        SetAttribute(Attribute::Reset)
    )?;
    if let Some((fg, bg)) = palette {
        queue!(
            &mut output,
            SetForegroundColor(Color::AnsiValue(fg)),
            SetBackgroundColor(Color::AnsiValue(bg)),
        )?;
    }
    queue!(
        &mut output,
        SetAttribute(Attribute::Bold),
        Print(text),
        SetAttribute(Attribute::Reset),
        RestorePosition,
    )?;
    output.flush()
}

/// `text` as one row of `cols` cells (cut or padded).
#[must_use]
pub fn fit_row(text: &str, cols: u16) -> String {
    fit(text, cols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_banners_are_the_ones_with_nothing_to_send_input_to() {
        assert!(!ConnectionBanner::Degraded.modal());
        assert!(!ConnectionBanner::Gone.modal());
        let reconnecting = ConnectionBanner::Reconnecting {
            attempt: 1,
            next_in: None,
            refused: false,
        };
        assert!(reconnecting.modal());
        assert_eq!(reconnecting.action_for('q'), Some(BannerAction::Quit));
        assert_eq!(
            reconnecting.action_for('d'),
            Some(BannerAction::DetachLocal)
        );
        assert_eq!(reconnecting.action_for('r'), None);
        assert_eq!(reconnecting.action_for('x'), None);
        let stalled = ConnectionBanner::Stalled {
            reason: "denied".into(),
        };
        assert_eq!(stalled.action_for('r'), Some(BannerAction::Retry));
    }

    #[test]
    fn texts_name_the_state_and_the_keys_it_answers() {
        assert_eq!(
            ConnectionBanner::Degraded.text(),
            "server not responding — retrying…"
        );
        assert_eq!(
            ConnectionBanner::Reconnecting {
                attempt: 3,
                next_in: Some(Duration::from_millis(2_300)),
                refused: false,
            }
            .text(),
            "connection lost — reconnecting (attempt 3, next in 3s) · q quit · d detach-local"
        );
        assert_eq!(
            ConnectionBanner::Reconnecting {
                attempt: 4,
                next_in: None,
                refused: true,
            }
            .text(),
            "host refuses this device (pair it again) — reconnecting (attempt 4…) · q quit · d detach-local"
        );
        assert_eq!(
            ConnectionBanner::Stalled {
                reason: "resync failed: denied".into()
            }
            .text(),
            "view out of sync with the server: resync failed: denied · press r to retry · q quit · d detach-local"
        );
    }

    #[test]
    fn painting_fills_one_row_and_keeps_the_cursor() {
        let mut out = Vec::new();
        paint(&mut out, &ConnectionBanner::Degraded, 0, 10).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("\x1b7"), "{text:?}");
        assert!(text.ends_with("\x1b8"), "{text:?}");
        assert!(text.contains(" server no"), "{text:?}");
        assert_eq!(
            row_text(&ConnectionBanner::Degraded, 50).chars().count(),
            50
        );
    }
}
