//! The grid as programs' queries are answered from it: every mode it applies, and its settings.

use crate::model::{GridMode, MouseProtocolMode, TerminalGrid};
use crate::style::{Color, Style, UnderlineStyle};
use bmux_terminal_protocol::QueriedTerminal;

fn narrow(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

impl QueriedTerminal for TerminalGrid {
    fn cursor_position(&self) -> (u16, u16) {
        let cursor = self.cursor();
        (narrow(cursor.row), narrow(cursor.col))
    }

    /// The modes `parser.rs` applies on `CSI ? mode h`.
    ///
    /// As in xterm, one mouse tracking mode is on at a time: the one the pane goes by, whatever
    /// others a program set before it.
    fn dec_mode(&self, mode: u16) -> Option<bool> {
        let protocol = self.protocol_state();
        let mouse = protocol.mouse_mode();
        Some(match mode {
            1 => protocol.application_cursor,
            6 => self.terminal_state.origin_mode,
            7 => self.autowrap(),
            80 => self.sixel_modes().display,
            9 => mouse == MouseProtocolMode::Press,
            25 => self.cursor().visible,
            47 | 1047 | 1049 => self.mode() == GridMode::Alternate,
            1000 => mouse == MouseProtocolMode::PressRelease,
            1002 => mouse == MouseProtocolMode::ButtonMotion,
            1003 => mouse == MouseProtocolMode::AnyMotion,
            1004 => protocol.focus_events,
            1005 => protocol.mouse_utf8,
            1006 => protocol.mouse_sgr,
            1007 => !protocol.alternate_scroll_off,
            1015 => protocol.mouse_urxvt,
            1048 => self.saved_cursors.of(self.mode()).saved,
            2004 => protocol.bracketed_paste,
            2026 => self.synchronized_update(),
            2031 => protocol.color_scheme_updates,
            8452 => self.sixel_modes().cursor_right,
            _ => return None,
        })
    }

    fn ansi_mode(&self, mode: u16) -> Option<bool> {
        (mode == 4).then_some(self.terminal_state.insert_mode)
    }

    fn keyboard_flags(&self) -> u8 {
        Self::keyboard_flags(self)
    }

    fn cursor_shape(&self) -> u8 {
        self.cursor_appearance().shape
    }

    fn scroll_margins(&self) -> (u16, u16) {
        let (top, bottom) = self
            .scroll_region()
            .unwrap_or_else(|| (0, self.height().saturating_sub(1)));
        (narrow(top + 1), narrow(bottom + 1))
    }

    fn rendition(&self) -> String {
        sgr(&self.current_style())
    }
}

/// The SGR parameters selecting `style`, whatever was selected before. Colors beyond the 16
/// ANSI ones have their operands in subparameters, as xterm writes them and Neovim reads them.
fn sgr(style: &Style) -> String {
    let mut parameters = vec!["0".to_string()];
    let flags = [
        (style.bold, "1"),
        (style.dim, "2"),
        (style.italic, "3"),
        (style.inverse, "7"),
        (style.hidden, "8"),
        (style.strike, "9"),
    ];
    parameters.extend(
        flags
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, code)| (*code).to_string()),
    );
    match style.underline_kind() {
        None => {}
        Some(UnderlineStyle::Single) => parameters.push("4".into()),
        Some(kind) => parameters.push(format!("4:{}", kind.sgr())),
    }
    for (color, normal, bright, extended) in [(style.fg, 30, 90, 38), (style.bg, 40, 100, 48)] {
        match color {
            Some(Color::Indexed(index @ 0..=7)) => {
                parameters.push((normal + u16::from(index)).to_string());
            }
            Some(Color::Indexed(index @ 8..=15)) => {
                parameters.push((bright + u16::from(index) - 8).to_string());
            }
            Some(color) => parameters.push(extended_color(extended, color)),
            None => {}
        }
    }
    if let Some(color) = style.underline_color {
        parameters.push(extended_color(58, color));
    }
    parameters.join(";")
}

fn extended_color(code: u16, color: Color) -> String {
    match color {
        Color::Indexed(index) => format!("{code}:5:{index}"),
        Color::Rgb { r, g, b } => format!("{code}:2::{r}:{g}:{b}"),
    }
}

#[cfg(test)]
mod tests {
    use crate::model::{GridLimits, TerminalGrid};
    use bmux_terminal_protocol::QueriedTerminal;

    const DEC_MODES: [u16; 22] = [
        1, 6, 7, 9, 25, 47, 80, 1000, 1002, 1003, 1004, 1005, 1006, 1007, 1015, 1047, 1048, 1049,
        2004, 2026, 2031, 8452,
    ];

    fn grid() -> TerminalGrid {
        TerminalGrid::new(20, 10, GridLimits::default()).unwrap()
    }

    #[test]
    fn every_mode_the_grid_applies_is_reported_as_set() {
        let mut grid = grid();
        for mode in DEC_MODES {
            for (action, set) in [('h', true), ('l', false), ('h', true), ('l', false)] {
                grid.process(format!("\x1b[?{mode}{action}").as_bytes());
                assert_eq!(grid.dec_mode(mode), Some(set), "mode {mode}{action}");
            }
        }
        for (bytes, set) in [(&b"\x1b[4h"[..], true), (b"\x1b[4l", false)] {
            grid.process(bytes);
            assert_eq!(grid.ansi_mode(4), Some(set));
        }
    }

    /// A mode the grid changes on and does not report would be reported unknown though it works.
    #[test]
    fn a_mode_that_changes_the_grid_is_reported() {
        for mode in 0..=3000_u16 {
            let (mut set, mut reset) = (grid(), grid());
            set.process(format!("\x1b[?{mode}h").as_bytes());
            reset.process(format!("\x1b[?{mode}l").as_bytes());
            let mut before = grid().snapshot(0, 10);
            let differs = [&set, &reset].iter().any(|grid| {
                let mut after = grid.snapshot(0, 10);
                (after.revision, before.revision) = (0, 0);
                (after.content_revision, before.content_revision) = (0, 0);
                after != before
            });
            assert_eq!(
                grid().dec_mode(mode).is_some(),
                DEC_MODES.contains(&mode),
                "mode {mode}"
            );
            assert!(!differs || DEC_MODES.contains(&mode), "mode {mode}");
        }
    }

    #[test]
    fn mode_reports_follow_the_state_they_share() {
        let mut grid = grid();
        // Each alternate screen mode asks which screen shows, whichever switched it.
        grid.process(b"\x1b[?1049h");
        assert_eq!(
            [47, 1047, 1049].map(|mode| grid.dec_mode(mode)),
            [Some(true); 3]
        );
        // Cursors are saved for each screen: this one saved none.
        assert_eq!(grid.dec_mode(1048), Some(false));
        grid.process(b"\x1b7");
        assert_eq!(grid.dec_mode(1048), Some(true));
        grid.process(b"\x1b[!p");
        assert_eq!(grid.dec_mode(1048), Some(false));
    }

    #[test]
    fn only_the_mouse_tracking_mode_in_effect_is_reported_set() {
        let tracking = |bytes: &[u8]| {
            let mut grid = grid();
            grid.process(bytes);
            [9, 1000, 1002, 1003].map(|mode| grid.dec_mode(mode) == Some(true))
        };
        // Programs that want every motion ask for the lesser modes first.
        assert_eq!(
            tracking(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h"),
            [false, false, false, true]
        );
        assert_eq!(
            tracking(b"\x1b[?9h\x1b[?1000h"),
            [false, true, false, false]
        );
        // The pane goes on with the mode left, and says so.
        assert_eq!(
            tracking(b"\x1b[?1000h\x1b[?1003h\x1b[?1003l"),
            [false, true, false, false]
        );
    }

    #[test]
    fn a_reported_rendition_selects_the_same_rendition() {
        for (set, reported) in [
            ("", "0"),
            ("1", "0;1"),
            ("1;2;3;4;7;8;9", "0;1;2;3;7;8;9;4"),
            ("4:3;58:2::1:2:3", "0;4:3;58:2::1:2:3"),
            ("58;5;9", "0;58:5:9"),
            ("31;102", "0;31;102"),
            ("38;5;200;48;5;17", "0;38:5:200;48:5:17"),
            ("38;2;4;5;6;48;2;1;2;3", "0;38:2::4:5:6;48:2::1:2:3"),
        ] {
            let mut grid = grid();
            grid.process(format!("\x1b[{set}m").as_bytes());
            assert_eq!(grid.rendition(), reported, "{set}");
            let style = grid.current_style();
            // Sent back over any other rendition, the report selects this one.
            grid.process(format!("\x1b[1;4;7;35;45m\x1b[{reported}m").as_bytes());
            assert_eq!(grid.current_style(), style, "{set}");
        }
    }

    #[test]
    fn scroll_margins_are_reported_as_set_and_as_the_screen() {
        let mut grid = grid();
        assert_eq!(grid.scroll_margins(), (1, 10));
        grid.process(b"\x1b[3;7r");
        assert_eq!(grid.scroll_margins(), (3, 7));
        grid.resize(20, 12).unwrap();
        assert_eq!(grid.scroll_margins(), (1, 12));
    }
}
