//! Synchronous shell lifecycle client, hosted by the ordinary BMUX executable.
//! No daemon discovery or config resolution is needed for a per-execution socket.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;

fn integration(kind: &str) -> Result<&'static str, String> {
    match kind {
        "bash" => Ok(include_str!("integration/bash.sh")),
        "zsh" => Ok(include_str!("integration/zsh.sh")),
        "fish" => Ok(include_str!("integration/fish.fish")),
        _ => Err("supported startup integration kinds are bash, zsh and fish".into()),
    }
}

const PROTOCOL: &str = "bmux-shell-invocation/1";

/// The host's answer to a shell in another terminal than its pane's, as under a tmux or in an
/// editor started from the pane.
pub(crate) const ELSEWHERE: &str = "shell_in_other_terminal";

/// Handle the private shell callback mode before ordinary CLI startup.
///
/// # Errors
/// Returns an error for invalid arguments, unavailable hosts or rejected boundaries.
pub fn try_run() -> Result<Option<u8>, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("__shell-integration") {
        let [_, kind] = args.as_slice() else {
            return Err("expected shell kind".into());
        };
        print!("{}", integration(kind)?);
        return Ok(Some(0));
    }
    if args.first().map(String::as_str) != Some("__shell-invocation") {
        return Ok(None);
    }
    let [_, operation, shell, shell_pid, text, cwd, errors @ ..] = args.as_slice() else {
        return Err("invalid shell invocation callback".into());
    };
    match errors {
        [] => {}
        [descriptor] if descriptor == "3" => show_errors_on_descriptor_3(),
        _ => return Err("invalid shell invocation callback".into()),
    }
    let endpoint = std::env::var("APPLICATION_RESURRECTION_HOST")
        .map_err(|_| "application host unavailable")?;
    let path = endpoint
        .strip_prefix("v1:")
        .ok_or("unsupported application host")?;
    let mut stream =
        match bmux_socket_path::address(std::path::Path::new(path)).and_then(UnixStream::connect) {
            Ok(stream) => stream,
            // The shell outlived its pane or server, as under a tmux started from the pane.
            // Its prompts have nobody to report to, and no error to show.
            Err(error) if host_ended(&error) => return Ok(Some(1)),
            Err(error) => return Err(error.to_string()),
        };
    // The host answers once the boundary's metadata has arrived on its other
    // paths, which a loaded host can delay many seconds. Wait for that answer:
    // giving up early drops the boundary (and a nested replay with it). Only a
    // host past its own hang guard is abandoned.
    let timeout = Some(crate::host::HANG_GUARD + std::time::Duration::from_secs(30));
    stream
        .set_read_timeout(timeout)
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(timeout)
        .map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "protocol": PROTOCOL, "operation": operation, "shell": shell,
        "text": text, "cwd": cwd, "shell_pid": shell_pid.parse::<u32>().map_err(|_| "invalid shell PID")?,
    });
    let mut bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
    if bytes.len() >= 16_384 {
        return Err("shell invocation callback exceeds frame limit".into());
    }
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut response = Vec::new();
    std::io::Read::take(&mut reader, 16_384)
        .read_until(b'\n', &mut response)
        .map_err(|error| error.to_string())?;
    if response.len() >= 16_384 || response.last() != Some(&b'\n') {
        return Err("invalid shell callback response".into());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&response).map_err(|error| error.to_string())?;
    if runs_elsewhere(&value) {
        // Its commands are none of the pane's: nothing to report, and no error to show.
        return Ok(Some(1));
    }
    validate_response(&value)?;
    if operation == "location" {
        if let Some(cwd) = value["replay"].as_str() {
            print!("{cwd}");
        }
        return Ok(Some(0));
    }
    if value["replay"].is_string() {
        // Terminal output only signals readiness. The pane owner retrieves the
        // command over its authenticated lifecycle service, never from OSC data.
        let token = std::env::var("BMUX_SHELL_MARKER").map_err(|_| "shell marker unavailable")?;
        print!("\u{1b}]633;bmux;{token};nested-ready\u{7}");
    }
    Ok(Some(0))
}

/// Make descriptor 3 standard error. The hooks discard standard error until here: what is
/// written there before is that this program cannot start.
fn show_errors_on_descriptor_3() {
    // SAFETY: only descriptor numbers are passed, and nothing here owns descriptor 3. If the
    // caller did not open it, both calls fail and change nothing.
    unsafe {
        libc::dup2(3, libc::STDERR_FILENO);
        libc::close(3);
    }
}

/// Whether connecting failed because no host listens there any more: its socket is gone, or
/// left behind by a host that was killed.
fn host_ended(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

fn runs_elsewhere(response: &serde_json::Value) -> bool {
    response["protocol"] == PROTOCOL
        && response["ok"] == false
        && response["error"]["code"] == ELSEWHERE
}

fn validate_response(value: &serde_json::Value) -> Result<(), String> {
    if value["protocol"] != PROTOCOL {
        return Err("invalid shell callback response protocol".into());
    }
    if value["ok"] == true {
        return Ok(());
    }
    // Old hosts omit error codes. Never print arbitrary host-provided text or
    // control characters to the user's terminal.
    let code = value["error"]["code"].as_str().filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    });
    Err(code.map_or_else(
        || "shell invocation boundary rejected".into(),
        |code| format!("shell invocation boundary rejected ({code})"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_preserve_legacy_success_and_rejection() {
        assert!(validate_response(&serde_json::json!({"protocol": PROTOCOL, "ok": true})).is_ok());
        assert_eq!(
            validate_response(&serde_json::json!({"protocol": PROTOCOL, "ok": false})).unwrap_err(),
            "shell invocation boundary rejected"
        );
        assert_eq!(validate_response(&serde_json::json!({"protocol": PROTOCOL, "ok": false, "error": {"code": "launch_not_bound"}})).unwrap_err(), "shell invocation boundary rejected (launch_not_bound)");
        assert_eq!(
            validate_response(
                &serde_json::json!({"protocol": PROTOCOL, "error": {"code": "secret\u{1b}[31m"}})
            )
            .unwrap_err(),
            "shell invocation boundary rejected"
        );
        assert!(validate_response(&serde_json::json!({"protocol": "other", "ok": true})).is_err());
    }

    #[test]
    fn only_a_shell_in_another_terminal_is_refused_silently() {
        for (code, silent) in [
            (ELSEWHERE, true),
            ("owner_terminal_mismatch", false),
            ("callback_terminal_mismatch", false),
            ("shell_executable_mismatch", false),
        ] {
            let response =
                serde_json::json!({"protocol": PROTOCOL, "ok": false, "error": {"code": code}});
            assert_eq!(runs_elsewhere(&response), silent, "{code}");
            assert!(validate_response(&response).is_err());
        }
    }

    fn executable(path: &std::path::Path, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_str().unwrap().to_owned()
    }

    #[test]
    fn a_host_that_ended_is_told_from_one_that_fails() {
        let directory = bmux_test_tmp::scratch_dir("bmux-ended-host");
        let socket = directory.join("s");
        assert!(host_ended(&UnixStream::connect(&socket).unwrap_err()));
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(host_ended(&UnixStream::connect(&socket).unwrap_err()));
        assert!(!host_ended(&std::io::ErrorKind::PermissionDenied.into()));
    }

    /// A nested Bash calls back at its prompt whatever its version, also when its
    /// startup files set `PROMPT_COMMAND` first. Before 5.1 only the first element
    /// of an array runs, so a hook added as a second one never did.
    #[test]
    fn nested_bash_hooks_the_prompt_of_every_version() {
        for (version, startup, runs) in [
            ("3 2", "PROMPT_COMMAND=(user_prompt)", "user prompt"),
            ("3 2", "PROMPT_COMMAND='user_prompt;'", "user prompt"),
            ("5 0", "export PROMPT_COMMAND=user_prompt", "user prompt"),
            ("5 0", "unset PROMPT_COMMAND", "prompt"),
            ("5 1", "PROMPT_COMMAND=(user_prompt)", "user prompt"),
            ("5 3", "unset PROMPT_COMMAND", "prompt"),
        ] {
            // Which elements a prompt runs is the version's own rule, emulated
            // here: the Bash on PATH is one version only.
            let prompt = if matches!(version, "3 2" | "5 0") {
                "eval \"$PROMPT_COMMAND\""
            } else {
                "for entry in \"${PROMPT_COMMAND[@]}\"; do eval \"$entry\"; done"
            };
            let integration = integration("bash")
                .unwrap()
                .replace("$- == *i* && ", "")
                .replace("BASH_VERSINFO", "TEST_VERSINFO");
            let directory = bmux_test_tmp::scratch_dir("bmux-nested-bash");
            let callback = executable(
                &directory.join("callback"),
                // Errors come through descriptor 3, as the hooks ask for.
                "[ \"$2\" = location ] || printf '%s\\n' \"$2\" >&3",
            );
            let script = format!(
                r"TEST_VERSINFO=({version})
user_prompt() {{ printf 'user\n' >&2; }}
APPLICATION_RESURRECTION_HOST=v1:test BMUX_SHELL_CALLBACK='{callback}'
{startup}
{integration}
trap - DEBUG
{prompt}
export -p | grep -q ' PROMPT_COMMAND=' && printf 'exported\n' >&2
:
"
            );
            let output = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-c", &script])
                .env_remove("PROMPT_COMMAND")
                .output()
                .unwrap();
            let text = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{version}, {startup}: {text}");
            assert_eq!(
                text.split_whitespace().collect::<Vec<_>>().join(" "),
                runs,
                "{version}, {startup}"
            );
        }
    }
}
