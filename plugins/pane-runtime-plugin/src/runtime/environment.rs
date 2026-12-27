//! Native environment transport belongs to the execution contract, not bootstrap.
use bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry;

use crate::platform::host::environment as native;

pub(super) fn validate(entries: &[EnvironmentEntry]) -> Result<(), String> {
    if entries.len() > 4096 {
        return Err("environment entry limit exceeded".into());
    }
    let mut bytes = 0_usize;
    for (index, entry) in entries.iter().enumerate() {
        bytes = bytes
            .saturating_add(entry.key.len())
            .saturating_add(entry.value.len());
        if bytes > 1024 * 1024
            || !native::valid(entry)
            || entries[..index]
                .iter()
                .any(|prior| native::keys_equal(&prior.key, &entry.key))
        {
            return Err("invalid, duplicate, incompatible, or oversized native environment".into());
        }
    }
    Ok(())
}

/// Replace the command's environment with exactly `entries` (already validated
/// at admission). Nothing is added at spawn, not even `SHELL`.
pub(super) fn apply_exact(
    command: &mut bmux_pty::SpawnCommand,
    entries: &[EnvironmentEntry],
) -> Result<(), String> {
    command.env_clear();
    for entry in entries {
        if !native::valid(entry) {
            return Err("invalid native environment entry".into());
        }
        let (Some(key), Some(value)) = (native::decode(&entry.key), native::decode(&entry.value))
        else {
            return Err("undecodable native environment entry".into());
        };
        command.env(key, value);
    }
    command.exact_environment();
    Ok(())
}

/// Only emulated-terminal identity changes; no bootstrap directory or hooks.
pub(super) fn terminal_environment(
    mut entries: Vec<EnvironmentEntry>,
    command: &bmux_pty::SpawnCommand,
) -> Vec<EnvironmentEntry> {
    const OWNED: &[&str] = &[
        "TERM",
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "BMUX_PANE",
        "BMUX_PANE_ID",
        "BMUX_IMAGE_PROTOCOL",
    ];
    const OUTER: &[&str] = &[
        "LC_TERMINAL",
        "LC_TERMINAL_VERSION",
        "KITTY_WINDOW_ID",
        "KITTY_LISTEN_ON",
        "APPLICATION_RESURRECTION_HOST",
    ];
    entries.retain(|entry| {
        !OWNED
            .iter()
            .chain(OUTER)
            .any(|key| native::keys_equal(&entry.key, &native::encode(std::ffi::OsStr::new(key))))
    });
    for key in OWNED {
        if let Some(value) = command.get_env(key) {
            entries.push(EnvironmentEntry {
                key: native::encode(std::ffi::OsStr::new(key)),
                value: native::encode(value),
                encoding: Some(native::ENCODING.into()),
            });
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, value: &str) -> EnvironmentEntry {
        EnvironmentEntry {
            key: native::encode(std::ffi::OsStr::new(key)),
            value: native::encode(std::ffi::OsStr::new(value)),
            encoding: Some(native::ENCODING.into()),
        }
    }

    #[test]
    fn caller_routing_survives_terminal_overlay() {
        let mut command = bmux_pty::SpawnCommand::new("fixture");
        command.env("TERM", "screen-256color");
        command.env("BMUX_PANE_ID", "this-pane");
        let entries = vec![
            entry("NATIVE", "日本語"),
            entry("EMPTY", ""),
            entry("BMUX_RUNTIME_DIR", "/caller/runtime"),
            entry("TERM", "outer"),
            entry("BMUX_PANE_ID", "calling-pane"),
        ];
        assert!(validate(&entries).is_ok());
        let overlaid = terminal_environment(entries, &command);
        for expected in [
            entry("NATIVE", "日本語"),
            entry("EMPTY", ""),
            entry("BMUX_RUNTIME_DIR", "/caller/runtime"),
            entry("TERM", "screen-256color"),
            entry("BMUX_PANE_ID", "this-pane"),
        ] {
            assert!(
                overlaid
                    .iter()
                    .any(|e| e.key == expected.key && e.value == expected.value)
            );
        }
        assert!(validate(&overlaid).is_ok());
    }

    /// The pane decides whether there is 24-bit color, not the terminal the caller runs in.
    #[test]
    fn color_support_is_the_panes_whatever_the_caller_has() {
        let color_term = |pane_term: &str, caller: Vec<EnvironmentEntry>| {
            let mut command = bmux_pty::SpawnCommand::new("fixture");
            super::super::configure_pane_terminal_env(&mut command, pane_term, None);
            let overlaid = terminal_environment(caller, &command);
            assert!(validate(&overlaid).is_ok());
            let key = entry("COLORTERM", "").key;
            overlaid
                .into_iter()
                .find(|entry| entry.key == key)
                .map(|entry| entry.value)
        };
        let truecolor = Some(entry("COLORTERM", "truecolor").value);
        for caller in [vec![], vec![entry("COLORTERM", "24bit")]] {
            assert_eq!(color_term("bmux-256color", caller.clone()), truecolor);
            assert_eq!(color_term("dumb", caller), None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_pseudo_environment_survives_validation_and_overlay() {
        let entries = vec![
            entry("=C:", "C:\\work"),
            entry("=ExitCode", "00000000"),
            entry("=ExitCodeAscii", "A"),
        ];
        assert!(validate(&entries).is_ok());
        let overlaid =
            terminal_environment(entries.clone(), &bmux_pty::SpawnCommand::new("cmd.exe"));
        for expected in entries {
            assert!(
                overlaid
                    .iter()
                    .any(|entry| entry.key == expected.key && entry.value == expected.value)
            );
        }
        assert!(validate(&overlaid).is_ok());
        assert!(validate(&[entry("=ExitCode", "0"), entry("=exitcode", "1")]).is_err());
        for key in ["=", "==", "=ExitCode=Value"] {
            assert!(validate(&[entry(key, "0")]).is_err());
        }
    }

    #[test]
    fn invalid_duplicate_and_foreign_encoding_are_rejected() {
        for entries in [
            vec![entry("", "x")],
            vec![entry("A=B", "x")],
            vec![entry("A", "x\0y")],
            vec![entry("A", "1"), entry("A", "2")],
        ] {
            assert!(validate(&entries).is_err());
        }
        let mut foreign = entry("A", "B");
        foreign.encoding = Some("unknown-native-format".into());
        assert!(validate(&[foreign]).is_err());
    }
}
