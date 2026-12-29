//! What programs in the panes are told of the colors they are shown in.
//!
//! The server answers a program that asks (`OSC 10`, `CSI ? 996 n`) and tells one that
//! subscribed (mode 2031), but only the client knows what it draws: the colors its appearance
//! chose, else those its own terminal has. It says so once connected and on each change
//! (`attach-terminal-colors-v1`), in the background: nothing waits for it.

use bmux_appearance::RuntimeTerminalColors;
use bmux_pane_runtime_plugin_api::attach_terminal_colors_v1::{TerminalColors, client};
use bmux_tui::capabilities::TerminalColorReport;

use super::background_call::BackgroundCall;
use super::state::AttachViewState;

/// Colors nobody chose or knows.
const NOTHING: TerminalColors = TerminalColors {
    foreground: None,
    background: None,
    cursor: None,
    palette: Vec::new(),
    chosen: false,
};

/// What the server was told, and the call telling it.
#[derive(Default)]
pub(super) struct ColorReport {
    /// The colors chosen last, once told; the terminal's own do not change.
    told: Option<RuntimeTerminalColors>,
    call: BackgroundCall<()>,
}

impl ColorReport {
    /// A new connection knows nothing yet.
    pub(super) fn reconnected(&mut self) {
        *self = Self::default();
    }

    /// Tell the server when `chosen` changed, or was never told. One call at a time: a
    /// change meanwhile is told in the pass after it.
    pub(super) fn update(&mut self, view_state: &AttachViewState, chosen: &RuntimeTerminalColors) {
        if self.call.running() || self.told.as_ref() == Some(chosen) || view_state.observation_only
        {
            return;
        }
        let Some(services) = view_state.async_services.as_ref() else {
            return;
        };
        let first = self.told.replace(chosen.clone()).is_none();
        let colors = drawn(chosen, &view_state.host_colors);
        // The server assumes what a client that says nothing has.
        if first && colors == NOTHING {
            return;
        }
        self.call.start(services, move |mut services| async move {
            // An older server has no such service: its programs hear what they always did.
            match client::report_colors(&mut services, colors).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    switchy_log::debug!(?error, "attach.terminal_colors.rejected");
                }
                Err(error) => switchy_log::debug!(%error, "attach.terminal_colors.failed"),
            }
        });
    }

    /// The call in flight came back; pending while there is none.
    pub(super) async fn finished(&mut self) {
        let _ = self.call.finished().await;
    }
}

/// The colors of cells whose program chose none.
fn drawn(chosen: &RuntimeTerminalColors, host: &TerminalColorReport) -> TerminalColors {
    if chosen.is_empty() {
        let hex = |color: Option<bmux_color::Rgb>| {
            color.map(|color| format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b))
        };
        return TerminalColors {
            foreground: hex(host.foreground),
            background: hex(host.background),
            ..NOTHING
        };
    }
    TerminalColors {
        foreground: chosen.foreground.clone(),
        background: chosen.background.clone(),
        cursor: chosen.cursor.clone(),
        palette: chosen.palette.clone(),
        chosen: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_colors_go_before_the_terminals_own() {
        let mut host = TerminalColorReport::default();
        assert_eq!(drawn(&RuntimeTerminalColors::default(), &host), NOTHING);
        assert!(host.observe(b"\x1b]11;rgb:fafa/fafa/f0f0\x1b\\"));
        let own = drawn(&RuntimeTerminalColors::default(), &host);
        assert_eq!(own.background.as_deref(), Some("#fafaf0"));
        assert!(!own.chosen);

        let chosen = RuntimeTerminalColors {
            background: Some("#101820".to_owned()),
            ..RuntimeTerminalColors::default()
        };
        let drawn = drawn(&chosen, &host);
        assert_eq!(drawn.background.as_deref(), Some("#101820"));
        assert!(drawn.chosen);
    }
}
