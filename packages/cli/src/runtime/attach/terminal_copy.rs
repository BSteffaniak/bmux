//! Copies through the outer terminal (OSC 52), for an attachment whose machine is not the one the
//! user sits at, or has no clipboard.
//!
//! The terminal puts the text on the clipboard of the machine it runs on, also across SSH and
//! through multiplexers that forward the sequence. It never answers, so whether it took the text
//! is unknown. The sequence waits here until the attach loop is between two frames, and leaves
//! through the writer frames go through.

use std::ffi::OsStr;

use bmux_config::ClipboardCopyToTerminal;
use bmux_error::Result;

/// Which clipboards a copy goes to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyRoute {
    /// This machine's.
    #[default]
    Local,
    /// This machine's, or the terminal's when that fails.
    LocalElseTerminal,
    /// The terminal's.
    Terminal,
    /// The terminal's and this machine's: a display forwarded over SSH is the user's own, and
    /// serves them where the terminal ignores OSC 52 or the text is too long for it.
    Both,
}

/// Where an attach process runs, as far as copies care.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyPlace {
    /// Inside an SSH session: this machine's clipboard is not the user's.
    pub ssh: bool,
    /// This machine's clipboard is that of an X11 display elsewhere (`ssh -X`).
    pub forwarded_display: bool,
    /// The user chose how to copy (`BMUX_CLIPBOARD_BACKEND=command`), perhaps with a command of
    /// their own that reaches the machine they sit at.
    pub backend_chosen: bool,
}

impl CopyPlace {
    pub fn detect() -> Self {
        Self::from_environment(std::env::consts::OS, |name| std::env::var_os(name))
    }

    fn from_environment<V: AsRef<OsStr>>(os: &str, variable: impl Fn(&str) -> Option<V>) -> Self {
        let ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|name| variable(name).is_some());
        // macOS and Windows have one clipboard, whatever X11 display programs may use. A
        // display of this machine names no host (`:0`).
        let forwarded_display = ssh
            && !matches!(os, "macos" | "windows")
            && variable("DISPLAY")
                .and_then(|display| {
                    let display = display.as_ref().to_str()?;
                    Some(display.rsplit_once(':')?.0.to_owned())
                })
                .is_some_and(|host| !host.is_empty() && host != "unix");
        let backend_chosen = variable(bmux_clipboard::BACKEND_ENV)
            .is_some_and(|backend| backend.as_ref() == bmux_clipboard::COMMAND_BACKEND);
        Self {
            ssh,
            forwarded_display,
            backend_chosen,
        }
    }
}

impl CopyRoute {
    pub const fn new(setting: ClipboardCopyToTerminal, place: CopyPlace) -> Self {
        match setting {
            ClipboardCopyToTerminal::Never => Self::Local,
            ClipboardCopyToTerminal::Always => Self::Terminal,
            ClipboardCopyToTerminal::Auto if place.backend_chosen => Self::LocalElseTerminal,
            ClipboardCopyToTerminal::Auto if place.forwarded_display => Self::Both,
            ClipboardCopyToTerminal::Auto if place.ssh => Self::Terminal,
            ClipboardCopyToTerminal::Auto => Self::LocalElseTerminal,
        }
    }
}

/// Where a copied text went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopiedTo {
    Clipboard,
    Terminal,
}

/// An attachment's copies: where they go, and the one the terminal has yet to be given.
#[derive(Debug, Default)]
pub struct TerminalCopies {
    /// `None` when the attachment has no terminal of its own (a native window, a headless
    /// view), whose copies are all local.
    place: Option<CopyPlace>,
    route: CopyRoute,
    /// The newest sequence; an older one it replaced would be off the clipboard at once.
    pending: Option<Vec<u8>>,
}

impl TerminalCopies {
    pub fn new(setting: ClipboardCopyToTerminal, place: Option<CopyPlace>) -> Self {
        let mut copies = Self {
            place,
            ..Self::default()
        };
        copies.configure(setting);
        copies
    }

    /// Follow `setting` from here on.
    pub fn configure(&mut self, setting: ClipboardCopyToTerminal) {
        self.route = self
            .place
            .map_or(CopyRoute::Local, |place| CopyRoute::new(setting, place));
        if matches!(self.route, CopyRoute::Local) {
            self.pending = None;
        }
    }

    /// Copy `text` as the route says, `local` being the copy to this machine's clipboard.
    pub fn copy(&mut self, text: &str, local: impl FnOnce(&str) -> Result<()>) -> Result<CopiedTo> {
        match self.route {
            CopyRoute::Local => local(text).map(|()| CopiedTo::Clipboard),
            CopyRoute::Terminal => self.queue(text),
            CopyRoute::LocalElseTerminal => match local(text) {
                Ok(()) => {
                    // Older than this text, which it must not replace.
                    self.pending = None;
                    Ok(CopiedTo::Clipboard)
                }
                Err(error) => {
                    switchy_log::debug!(%error, "no local clipboard; copying through the terminal");
                    self.queue(text)
                        .map_err(|refused| neither(&refused, &error))
                }
            },
            CopyRoute::Both => {
                let queued = self.queue(text);
                match local(text) {
                    Ok(()) => {
                        if queued.is_err() {
                            // What is still held is older than this text.
                            self.pending = None;
                        }
                        Ok(CopiedTo::Clipboard)
                    }
                    Err(error) => {
                        switchy_log::debug!(%error, "copying to the forwarded display failed");
                        queued.map_err(|refused| neither(&refused, &error))
                    }
                }
            }
        }
    }

    fn queue(&mut self, text: &str) -> Result<CopiedTo> {
        let Some(sequence) = bmux_tui::clipboard::osc52_copy(text) else {
            bmux_error::bail!(
                "too long for the terminal: {} KB, at most {} KB",
                text.len().div_ceil(1000),
                bmux_tui::clipboard::MAX_OSC52_TEXT / 1000
            );
        };
        self.pending = Some(sequence);
        Ok(CopiedTo::Terminal)
    }

    /// The bytes the terminal is still to be given. Write them between frames.
    pub const fn take_pending(&mut self) -> Option<Vec<u8>> {
        self.pending.take()
    }
}

/// Why neither the terminal nor this machine's clipboard was given the text. The terminal's
/// reason is first, as the status bar may cut the end off.
fn neither(terminal: &bmux_error::Error, local: &bmux_error::Error) -> bmux_error::Error {
    bmux_error::err!("{terminal}; the clipboard failed too: {local}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: CopyPlace = CopyPlace {
        ssh: false,
        forwarded_display: false,
        backend_chosen: false,
    };

    fn place(os: &str, variables: &[(&str, &str)]) -> CopyPlace {
        CopyPlace::from_environment(os, |name| {
            variables
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value)
        })
    }

    fn auto(os: &str, variables: &[(&str, &str)]) -> CopyRoute {
        CopyRoute::new(ClipboardCopyToTerminal::Auto, place(os, variables))
    }

    #[test]
    fn auto_uses_the_terminal_inside_ssh_and_without_a_local_clipboard() {
        for os in ["linux", "macos", "windows"] {
            assert_eq!(auto(os, &[]), CopyRoute::LocalElseTerminal, "{os}");
            for ssh in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
                assert_eq!(auto(os, &[(ssh, "x")]), CopyRoute::Terminal, "{os} {ssh}");
            }
        }
        // The remote machine's own desktop is not the user's.
        let remote_desktop = [("SSH_TTY", "/dev/pts/1"), ("DISPLAY", ":0")];
        assert_eq!(auto("linux", &remote_desktop), CopyRoute::Terminal);
    }

    #[test]
    fn a_mac_over_ssh_copies_through_the_terminal_whatever_its_display() {
        for display in [
            "localhost:10.0",
            "/private/tmp/com.apple.launchd.x/org.xquartz:0",
        ] {
            let variables = [("SSH_CONNECTION", "a 1 b 22"), ("DISPLAY", display)];
            assert_eq!(auto("macos", &variables), CopyRoute::Terminal, "{display}");
        }
    }

    #[test]
    fn a_forwarded_display_is_the_users_clipboard_too() {
        let ssh = ("SSH_CONNECTION", "a 1 b 22");
        let forwarded = [ssh, ("DISPLAY", "localhost:10.0")];
        assert_eq!(auto("linux", &forwarded), CopyRoute::Both);
        assert_eq!(
            auto("linux", &[ssh, ("DISPLAY", "unix:0")]),
            CopyRoute::Terminal
        );
        // Without SSH, a display elsewhere is simply this session's clipboard.
        assert_eq!(auto("linux", &forwarded[1..]), CopyRoute::LocalElseTerminal);
    }

    #[test]
    fn a_chosen_backend_is_used_first_also_inside_ssh() {
        let ssh = ("SSH_CONNECTION", "a 1 b 22");
        let chosen = ("BMUX_CLIPBOARD_BACKEND", "command");
        let forwarded = ("DISPLAY", "localhost:10.0");
        for os in ["linux", "macos", "windows"] {
            for variables in [&[chosen][..], &[ssh, chosen], &[ssh, forwarded, chosen]] {
                let route = auto(os, variables);
                assert_eq!(route, CopyRoute::LocalElseTerminal, "{os} {variables:?}");
            }
            // Anything else chooses nothing.
            let unknown = ("BMUX_CLIPBOARD_BACKEND", "");
            assert_eq!(auto(os, &[ssh, unknown]), CopyRoute::Terminal, "{os}");
        }
    }

    #[test]
    fn always_and_never_ignore_the_place() {
        let chosen = ("BMUX_CLIPBOARD_BACKEND", "command");
        for variables in [
            &[][..],
            &[("SSH_TTY", "x"), ("DISPLAY", "localhost:10.0")],
            &[("SSH_TTY", "x"), chosen],
        ] {
            let place = place("linux", variables);
            assert_eq!(
                CopyRoute::new(ClipboardCopyToTerminal::Always, place),
                CopyRoute::Terminal
            );
            assert_eq!(
                CopyRoute::new(ClipboardCopyToTerminal::Never, place),
                CopyRoute::Local
            );
        }
    }

    #[test]
    fn the_terminal_is_used_only_when_the_local_clipboard_fails() {
        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Auto, Some(LOCAL));
        assert_eq!(copies.copy("hi", |_| Ok(())).unwrap(), CopiedTo::Clipboard);
        assert_eq!(copies.take_pending(), None);

        let unavailable = |_: &str| bmux_error::bail!("clipboard backend unavailable");
        assert_eq!(copies.copy("hi", unavailable).unwrap(), CopiedTo::Terminal);
        assert_eq!(copies.take_pending().unwrap(), b"\x1b]52;c;aGk=\x07");
        assert_eq!(copies.take_pending(), None, "sent once");
    }

    #[test]
    fn without_a_terminal_every_copy_is_local() {
        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Always, None);
        assert_eq!(copies.copy("hi", |_| Ok(())).unwrap(), CopiedTo::Clipboard);
        assert!(copies.copy("hi", |_| bmux_error::bail!("refused")).is_err());
        assert_eq!(copies.take_pending(), None);
    }

    /// The terminal was too slow for "a" when a newer text reached only the local clipboard.
    #[test]
    fn a_copy_still_held_never_follows_a_newer_one() {
        let long = "x".repeat(bmux_tui::clipboard::MAX_OSC52_TEXT + 1);
        let forwarded = CopyPlace {
            ssh: true,
            forwarded_display: true,
            ..LOCAL
        };
        let unavailable = |_: &str| bmux_error::bail!("unavailable");
        for (place, newer) in [(forwarded, &*long), (LOCAL, &*long), (LOCAL, "b")] {
            let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Auto, Some(place));
            assert_eq!(copies.copy("a", unavailable).unwrap(), CopiedTo::Terminal);
            assert_eq!(copies.copy(newer, |_| Ok(())).unwrap(), CopiedTo::Clipboard);
            assert_eq!(copies.take_pending(), None, "{place:?}");
        }

        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Always, Some(LOCAL));
        copies.copy("a", unavailable).unwrap();
        copies.configure(ClipboardCopyToTerminal::Never);
        assert_eq!(copies.take_pending(), None);
    }

    #[test]
    fn text_too_long_for_the_terminal_says_so() {
        let ssh = CopyPlace { ssh: true, ..LOCAL };
        let long = "x".repeat(bmux_tui::clipboard::MAX_OSC52_TEXT + 1);
        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Auto, Some(ssh));
        let error = copies
            .copy(&long, |_| panic!("the remote clipboard is not the user's"))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "too long for the terminal: 75 KB, at most 74 KB"
        );
        assert_eq!(copies.take_pending(), None);

        // A forwarded display takes what the terminal cannot.
        let forwarded = CopyPlace {
            forwarded_display: true,
            ..ssh
        };
        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Auto, Some(forwarded));
        assert_eq!(copies.copy(&long, |_| Ok(())).unwrap(), CopiedTo::Clipboard);
        let gone = |_: &str| bmux_error::bail!("display gone");
        let both = "too long for the terminal: 75 KB, at most 74 KB; \
                    the clipboard failed too: display gone";
        assert_eq!(copies.copy(&long, gone).unwrap_err().to_string(), both);

        // Both reasons are told, as with a broken clipboard at the desk.
        let mut copies = TerminalCopies::new(ClipboardCopyToTerminal::Auto, Some(LOCAL));
        assert_eq!(copies.copy(&long, gone).unwrap_err().to_string(), both);
    }
}
