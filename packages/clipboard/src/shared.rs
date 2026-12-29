//! What of the clipboard may be handed to another process, and which clipboard that is.

use switchy_process::{Command, Stdio};

use super::{
    ClipboardDisplays, ClipboardError, ClipboardReadResult, SYSTEM, command_exists, native,
    read_payload_detailed,
};

/// The format by which password managers mark a secret on Linux.
pub const SECRET_FORMAT: &str = "x-kde-passwordManagerHint";

/// The failure to read text from a clipboard that holds none.
pub const NO_TEXT: &str = "clipboard has no text format";

/// The clipboard's contents, to hand over without anyone having asked for it: `None` when there
/// are none of a supported kind, or a program, such as a password manager, marked them as secret.
///
/// # Errors
/// Those of [`read_payload_detailed`], and when it cannot be told whether they are secret.
pub fn read_payload_to_share(
    prefer_image: bool,
) -> Result<Option<ClipboardReadResult>, ClipboardError> {
    if holds_secret()? {
        return Ok(None);
    }
    let read = match read_payload_detailed(prefer_image) {
        Err(ClipboardError::BackendFailed { message, .. }) if message == NO_TEXT => {
            return Ok(None);
        }
        read => read?,
    };
    // A secret may have been copied in between, and be what was read.
    Ok((!holds_secret()?).then_some(read))
}

/// Whether the clipboard's contents are marked as secret.
fn holds_secret() -> Result<bool, ClipboardError> {
    let displays = ClipboardDisplays::detect();
    displays.check_read_available(SYSTEM)?;
    native::holds_secret().or_else(|error| {
        for (program, args) in [
            ("wl-paste", &["--list-types"][..]),
            (
                "xclip",
                &["-selection", "clipboard", "-out", "-target", "TARGETS"],
            ),
        ] {
            if SYSTEM != "linux" || !displays.supports(SYSTEM, program) || !command_exists(program)
            {
                continue;
            }
            let mut process = Command::new(program);
            process
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if program == "wl-paste"
                && let Some(display) = &displays.wayland
            {
                process.env("WAYLAND_DISPLAY", display);
            }
            if let Ok(output) = process.output()
                && output.status.success()
            {
                let formats = String::from_utf8_lossy(&output.stdout);
                return Ok(formats.lines().any(|format| format.trim() == SECRET_FORMAT));
            }
        }
        // Nothing on macOS or Windows asks a command; there, and here, unknown is not shared.
        Err(error)
    })
}

#[cfg(feature = "simulator")]
pub use native::machine;
#[cfg(not(feature = "simulator"))]
pub use native::place::{desktop, machine};

/// Which of its machine's desktops this process uses the clipboard of. A simulated machine has
/// one clipboard, but says no more of it than a system that cannot tell.
#[cfg(feature = "simulator")]
#[must_use]
pub const fn desktop() -> Option<String> {
    None
}
