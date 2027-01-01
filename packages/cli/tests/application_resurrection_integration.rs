//! Real daemon/PTY/snapshot round trip with an application-protocol participant.
//!
//! Applications and shells reach their host over a Unix socket. The plugin has no other
//! transport, so where there are none the tests are ignored, with that reason.
#![cfg(all(
    feature = "bundled-plugin-application-resurrection",
    feature = "bundled-plugin-snapshot"
))]
#[allow(dead_code)]
mod support;

use bmux_pane_runtime_plugin_api::pane_runtime_commands::{self, client};
use std::time::{Duration, Instant};

/// Bounds a wait for something that must eventually happen. Never a budget:
/// reaching it means a hang, however loaded the machine.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Wait until `count` distinct shells have shown a prompt (each appends its pid
/// to `ready` at every prompt).
async fn wait_for_shells(ready: &std::path::Path, count: usize, server: &support::ServerEnv) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let shells = std::fs::read_to_string(ready).unwrap_or_default();
        if shells
            .lines()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            >= count
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{count} shells never reached their prompts; ready={shells:?}; server output: {}",
            server.server_output()
        );
        switchy_async::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for(path: &std::path::Path, expected: &str, server: &support::ServerEnv) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        if std::fs::read_to_string(path).is_ok_and(|text| text.contains(expected)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "missing {expected}; handshake path={}; contents={:?}; server output: {}",
            path.display(),
            std::fs::read_to_string(path),
            server.server_output_and_logs()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_restores(path: &std::path::Path, count: usize, server: &support::ServerEnv) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.lines().filter(|line| *line == "committed").count() == count + 1 {
            let welcomes = text
                .lines()
                .filter(|line| *line != "committed")
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(welcomes.len(), count + 1);
            assert!(welcomes[0]["restore"].is_null());
            for welcome in &welcomes[1..] {
                assert_eq!(
                    welcome["restore"]["application"],
                    "test",
                    "restoration {count} offered no application session: {text}; {}",
                    server.server_output_and_logs()
                );
                assert_eq!(
                    welcome["restore"]["session"],
                    format!("saved-selection:{}", path.display()),
                    "restoration selected another pane's application session"
                );
                assert_eq!(welcome["cwd"], welcomes[0]["cwd"], "restart changed cwd");
            }
            return;
        }
        assert!(
            Instant::now() < deadline,
            "missing restoration {count}: {text}; {}",
            server.server_output_and_logs()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn layout_root(
    connection: &mut bmux_client::BmuxClient,
    session: switchy_uuid::Uuid,
) -> serde_json::Value {
    use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
    let grant = attach::attach_session(
        connection,
        attach_runtime_commands::SessionSelector {
            id: Some(session),
            name: None,
        },
        true,
    )
    .await
    .unwrap()
    .unwrap();
    attach::attach_open(connection, session, grant.token)
        .await
        .unwrap()
        .unwrap();
    let layout = bmux_pane_runtime_plugin_api::attach_runtime_state::client::attach_layout_state(
        connection, session,
    )
    .await
    .unwrap()
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&layout.encoded).unwrap();
    value.get("layout_root").expect("layout root").clone()
}

fn bash_path() -> String {
    support::shell_path("bash")
}

/// Nested shells re-execute the shipped `bmux` binary as their lifecycle
/// callback. The private modes must bypass ordinary CLI startup on the real
/// executable entrypoint, or nested shell scopes silently never register.
#[test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
fn shipped_executable_serves_private_shell_callback_modes() {
    for (kind, marker) in [
        ("bash", "__shell-invocation"),
        ("zsh", "__shell-invocation"),
        ("fish", "__shell-invocation"),
    ] {
        let output = std::process::Command::new(support::bmux_binary())
            .args(["__shell-integration", kind])
            .env_remove("APPLICATION_RESURRECTION_HOST")
            .output()
            .expect("run shipped bmux executable");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(marker),
            "{kind} integration unavailable from shipped executable: {output:?}"
        );
    }
    let output = std::process::Command::new(support::bmux_binary())
        .args(["__shell-invocation", "prompt", "/bin/sh", "1", "", "/"])
        .env_remove("APPLICATION_RESURRECTION_HOST")
        .output()
        .expect("run shipped bmux executable");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("application host unavailable"),
        "shell callback must fail closed in its private mode, not CLI parsing: {output:?}"
    );
    // The hooks discard standard error, where the shell says that a callback cannot start.
    // The callback's own errors still arrive.
    #[cfg(unix)]
    {
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                "exec \"$0\" __shell-invocation prompt /bin/sh 1 '' / 3 3>&2 2>/dev/null",
            ])
            .arg(support::bmux_binary())
            .env_remove("APPLICATION_RESURRECTION_HOST")
            .output()
            .expect("run shipped bmux executable");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("application host unavailable"),
            "{output:?}"
        );
    }
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn application_session_survives_real_daemon_restart() {
    round_trip(false, &bash_path()).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn shell_application_session_survives_real_daemon_restart() {
    round_trip(true, &bash_path()).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn fish_application_session_survives_real_daemon_restart() {
    round_trip(true, &support::shell_path("fish")).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nushell_application_session_survives_real_daemon_restart() {
    round_trip(true, &support::shell_path("nu")).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn application_sessions_survive_repeated_sigkill_restarts() {
    restart_round_trip(false, &bash_path(), true, 2, 2).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn shell_application_session_survives_repeated_sigkill_restarts() {
    restart_round_trip(true, &bash_path(), true, 1, 2).await;
}

async fn round_trip(shell: bool, shell_program: &str) {
    restart_round_trip(shell, shell_program, false, 1, 1).await;
}

async fn restart_round_trip(
    shell: bool,
    shell_program: &str,
    abrupt: bool,
    pane_count: usize,
    restarts: usize,
) {
    nested_round_trip(shell, shell_program, abrupt, pane_count, restarts, &[]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nested_nushell_session_survives_repeated_restarts_and_manual_launch() {
    nested_round_trip(true, &bash_path(), false, 1, 2, &["nu"]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn deeply_nested_shells_survive_restart() {
    nested_round_trip(true, &bash_path(), false, 1, 2, &["nu", "nu"]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nested_fish_survives_restart() {
    nested_round_trip(true, &bash_path(), false, 1, 1, &["fish"]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nested_bash_survives_restart() {
    nested_round_trip(true, &bash_path(), false, 1, 1, &["bash"]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nested_zsh_survives_restart() {
    nested_round_trip(true, &bash_path(), false, 1, 1, &["zsh"]).await;
}

#[switchy_async::test]
#[cfg_attr(not(unix), ignore = "applications reach their host over a Unix socket")]
async fn nested_shell_survives_repeated_sigkill() {
    nested_round_trip(true, &bash_path(), true, 1, 2, &["nu"]).await;
}

/// Starts `shell` as a program that outlived its pane does (a tmux server, an editor): on a
/// terminal of its own, with the pane's environment `environment`. Runs a command that fails with
/// 7, then exits with the status the user sees after it. Returns everything it wrote and its
/// exit code.
#[cfg(unix)]
fn shell_of_a_daemon(shell: &str, environment: &[String]) -> (String, Option<i32>) {
    use bmux_pty::{PtyCommand, PtyEvent, PtySize};
    let mut process = PtyCommand::new("env")
        .arg("-i")
        .args(environment)
        .args([support::shell_path(shell).as_str(), "-i"])
        .current_dir("/")
        .spawn(PtySize {
            rows: 30,
            cols: 200,
        })
        .unwrap();
    let writer = process.writer().unwrap();
    let mut output = Vec::new();
    let deadline = Instant::now() + HANG_GUARD;
    // Nushell shows an error of its own for a command that fails.
    let mut failed = shell == "nu";
    let exit = if failed { "exit 7\r" } else { "exit $?\r" };
    let exit = if shell == "fish" {
        "exit $status\r"
    } else {
        exit
    };
    let mut typed = None::<Instant>;
    loop {
        match process.next_event_timeout(Duration::from_millis(100)) {
            Some(PtyEvent::Exited(exit)) => {
                return (String::from_utf8_lossy(&output).into_owned(), exit.code());
            }
            Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) => {
                // Fish and Nushell wait for a terminal to answer these.
                let asks = |query: &[u8]| bytes.windows(query.len()).any(|part| part == query);
                if asks(b"\x1b[c") || asks(b"\x1b[0c") {
                    let _ = writer.write(b"\x1b[?62;22c".to_vec());
                }
                if asks(b"\x1b[6n") {
                    let _ = writer.write(b"\x1b[1;1R".to_vec());
                }
                output.extend_from_slice(&bytes);
                if !failed && output.windows(6).any(|part| part == b"FAILED") {
                    failed = true;
                    typed = None;
                }
            }
            // Quiet: at its prompt. A shell still starting may drop what is typed, so it is
            // typed again after a while.
            None if !output.is_empty()
                && typed.is_none_or(|typed| typed.elapsed() > Duration::from_secs(10)) =>
            {
                // What it prints is not in the typed line, which the terminal echoes.
                let line = if failed {
                    exit
                } else {
                    "sh -c 'printf %s%s FAI LED; exit 7'\r"
                };
                let _ = writer.write(line.as_bytes().to_vec());
                typed = Some(Instant::now());
            }
            None => {}
        }
        assert!(
            Instant::now() < deadline,
            "{shell} never exited: {}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// A program started from a pane can open new shells on terminals of their own (tmux, an
/// editor): while the pane runs, long after its server ended, after the libraries its callback
/// image needs were removed, and after the image was. They work, and show no error but the
/// user's own. A refusal in the pane's own terminal is still shown
/// and logged.
#[cfg(unix)]
#[switchy_async::test]
async fn shells_in_a_terminal_of_their_own_print_no_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut server = support::ServerEnv::new("application-resurrection");
    server.isolate_shell_config();
    server.share_shell_callback_images();
    let home = server.root().join("home");
    // The startup integration the README gives for Bash. The pane's Zsh passes its own
    // generated startup directory on.
    std::fs::write(
        home.join(".bashrc"),
        r#"echo 'own message' >&2
if [[ -x ${BMUX_SHELL_CALLBACK:-} && -n ${BMUX_ROOT_SHELL_PID:-} && $BMUX_ROOT_SHELL_PID != $$ ]]; then
  eval "$("$BMUX_SHELL_CALLBACK" __shell-integration bash 2>/dev/null)"
fi
"#,
    )
    .unwrap();
    let saved = server.root().join("environment");
    let partial = server.root().join("environment.partial");
    std::fs::write(
        home.join(".zshrc"),
        format!(
            "echo 'own message' >&2\n\
             [[ -e '{0}' ]] || __fixture_save() {{ env -0 > '{1}' && mv '{1}' '{0}'; }}\n\
             (( $+functions[__fixture_save] )) && precmd_functions+=(__fixture_save)\n",
            saved.display(),
            partial.display()
        ),
    )
    .unwrap();
    server.write_config(&format!(
        "[general]\ndefault_shell = '{}'\n",
        support::shell_path("zsh")
    ));
    server.start();
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let mut connection =
        bmux_client::BmuxClient::connect(&endpoint, HANG_GUARD, "outlived-server-test")
            .await
            .unwrap();
    let session = client::new_session_with_runtime(&mut connection, Some("outlived".into()))
        .await
        .unwrap()
        .unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    while !saved.exists() {
        assert!(
            Instant::now() < deadline,
            "the pane's shell showed no prompt: {}",
            server.server_output()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }

    let environment = std::fs::read(&saved).unwrap();
    let mut environment: Vec<String> = environment
        .split(|byte| *byte == 0)
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .filter(|entry| entry.contains('='))
        .collect();
    let name = "BMUX_SHELL_CALLBACK=";
    let entry = environment
        .iter_mut()
        .find(|entry| entry.starts_with(name))
        .expect("the pane's callback");
    let image = entry[name.len()..].to_owned();
    // The image itself behind a script that records its calls.
    let callback = server.root().join("callback");
    let calls = server.root().join("calls");
    std::fs::write(
        &callback,
        format!(
            "#!/bin/sh\necho \"$1 $2\" >> '{}'\nexec '{image}' \"$@\"\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&callback, std::fs::Permissions::from_mode(0o700)).unwrap();
    *entry = format!("{name}{}", callback.display());

    for (server_runs, image) in [
        (true, "works"),
        (false, "works"),
        (false, "cannot start"),
        (false, "gone"),
    ] {
        if !server_runs && image == "works" {
            assert!(
                !server.server_output().contains("shell callback rejected"),
                "{}",
                server.server_output()
            );
            refusal_in_the_pane_is_shown(&mut connection, session.session_id, &server).await;
            server.stop();
        }
        if image == "cannot start" {
            // As a program whose loader is gone, so not run through a shell instead.
            std::fs::write(&callback, "#!/nonexistent/loader\n").unwrap();
        } else if image == "gone" {
            std::fs::remove_file(&callback).unwrap();
        }
        for shell in ["bash", "zsh", "fish", "nu"] {
            let _ = std::fs::remove_file(&calls);
            let (output, code) = shell_of_a_daemon(shell, &environment);
            let shown = output.to_lowercase();
            for complaint in [
                "error",
                "no such file",
                "not found",
                "denied",
                "refused",
                "rejected",
                "unavailable",
                "callback",
            ] {
                assert!(
                    !shown.contains(complaint),
                    "{shell}, server runs: {server_runs}, image {image}: {output}"
                );
            }
            assert!(
                !matches!(shell, "bash" | "zsh") || shown.contains("own message"),
                "{shell}, image {image}: {output}"
            );
            assert_eq!(
                code,
                Some(7),
                "{shell}, server runs: {server_runs}, image {image}: {output}"
            );
            let calls = std::fs::read_to_string(&calls).unwrap_or_default();
            assert_eq!(
                calls.contains("__shell-invocation location"),
                image == "works",
                "{shell} hooks: {calls:?}; {output}"
            );
        }
    }
    server.start();
    server.finish();
}

/// Calls back from the pane's own terminal naming a wrong shell: the pane's user sees the
/// refusal, and the server logs it.
#[cfg(unix)]
async fn refusal_in_the_pane_is_shown(
    connection: &mut bmux_client::BmuxClient,
    session: switchy_uuid::Uuid,
    server: &support::ServerEnv,
) {
    use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
    let panes = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
        connection,
        Some(session),
    )
    .await
    .unwrap()
    .unwrap();
    let grant = attach::attach_session(
        connection,
        attach_runtime_commands::SessionSelector {
            id: Some(session),
            name: None,
        },
        true,
    )
    .await
    .unwrap()
    .unwrap();
    attach::attach_open(connection, session, grant.token)
        .await
        .unwrap()
        .unwrap();
    let partial = server.root().join("refusal.partial");
    let refusal = server.root().join("refusal");
    client::pane_direct_input(
        connection,
        session,
        panes.panes[0].id,
        format!(
            "\"$BMUX_SHELL_CALLBACK\" __shell-invocation prompt '{}' $$ '' / 2> '{1}'; mv '{1}' '{2}'\n",
            support::shell_path("bash"),
            partial.display(),
            refusal.display()
        )
        .into_bytes(),
    )
    .await
    .unwrap()
    .unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    while !refusal.exists() {
        assert!(
            Instant::now() < deadline,
            "the pane's callback never ended: {}",
            server.server_output()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
    let refusal = std::fs::read_to_string(&refusal).unwrap();
    assert!(refusal.contains("(shell_executable_mismatch)"), "{refusal}");
    assert!(
        server.server_output().contains("shell callback rejected"),
        "{}",
        server.server_output()
    );
}

/// Give the shells of `server` startup files that append the shell's pid to the returned file at
/// every prompt.
fn record_prompts(server: &support::ServerEnv) -> std::path::PathBuf {
    // Supported startup integration for shells without an inherited vendor
    // autoload directory. No user startup files are modified by the product.
    // Every shell appends its pid here at each prompt: input is typed only once
    // the expected shell is reading it, never after a guessed startup delay.
    let shell_ready = server.root().join("shell-ready");
    std::fs::write(
        server.root().join("home/.bashrc"),
        format!(
            // First in PROMPT_COMMAND: the integration's DEBUG trap treats any
            // command run after its own prompt hook as the user's next command.
            // Startup files may replace XDG_DATA_DIRS, as NixOS's /etc/profile does
            // for a server started outside a login environment; nested shells
            // must still find their integration.
            r#"export XDG_DATA_DIRS=/usr/local/share:/usr/share
__fixture_ready() {{ printf '%s\n' "$$" >> '{0}'; }}
PROMPT_COMMAND=(__fixture_ready)
if [[ -n ${{BMUX_ROOT_SHELL_PID:-}} && $BMUX_ROOT_SHELL_PID != $$ && -x ${{BMUX_SHELL_CALLBACK:-}} ]]; then
  eval "$("$BMUX_SHELL_CALLBACK" __shell-integration bash)"
fi
"#,
            shell_ready.display()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(server.root().join("home/.config/fish")).unwrap();
    std::fs::write(
        server.root().join("home/.config/fish/config.fish"),
        format!(
            "function __fixture_ready --on-event fish_prompt\n    echo $fish_pid >> '{}'\nend\n",
            shell_ready.display()
        ),
    )
    .unwrap();

    std::fs::write(
        server.root().join("home/.zshrc"),
        format!(
            r#"if [[ -x ${{BMUX_SHELL_CALLBACK:-}} ]]; then
  eval "$("$BMUX_SHELL_CALLBACK" __shell-integration zsh)"
fi
__fixture_ready() {{ print -r -- "$$" >> '{}' }}
autoload -Uz add-zsh-hook
add-zsh-hook precmd __fixture_ready
"#,
            shell_ready.display()
        ),
    )
    .unwrap();
    shell_ready
}

async fn nested_round_trip(
    shell: bool,
    shell_program: &str,
    abrupt: bool,
    pane_count: usize,
    restarts: usize,
    nested: &[&str],
) {
    for nested_shell in nested {
        support::shell_path(nested_shell);
    }
    let mut server = support::ServerEnv::new("application-resurrection");
    server.isolate_shell_config();
    server.share_shell_callback_images();
    let shell_ready = record_prompts(&server);
    server.write_config(&format!(
        "[general]\ndefault_shell = '{shell_program}'\n[behavior]\nrestore_last_layout = true\n",
    ));
    let python = std::process::Command::new("which")
        .arg("python3")
        .output()
        .unwrap();
    assert!(
        python.status.success(),
        "python3 required for protocol process fixture"
    );
    let python = String::from_utf8(python.stdout).unwrap().trim().to_owned();
    let script = server.root().join("application.py");
    let result = server.root().join("offers.jsonl");
    std::fs::write(&script, r#"import json, os, socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ['APPLICATION_RESURRECTION_HOST'][3:])
f = s.makefile('rwb', buffering=0)
def send(value): f.write((json.dumps(value)+'\n').encode())
send(dict(protocol='application-resurrection/1',application='test',pid=os.getpid(),accept_restore=True))
welcome = json.loads(f.readline())
welcome['cwd'] = os.getcwd()
with open(sys.argv[1], 'a') as out: out.write(json.dumps(welcome)+'\n')
send(dict(operation='selection',revision=1,descriptor=dict(application='test',session='saved-selection:' + sys.argv[1])))
ack = json.loads(f.readline())
if ack != {'revision': 1}:
    raise RuntimeError('selection was not acknowledged: ' + repr(ack))
with open(sys.argv[1], 'a') as out: out.write('committed\n')
while True: time.sleep(1)
"#).unwrap();

    std::fs::create_dir_all(server.root().join("home/.config/nushell")).unwrap();
    std::fs::write(
        server.root().join("home/.config/nushell/config.nu"),
        format!("$env.config = ($env.config | upsert show_banner false | upsert hooks.pre_prompt [{{|| $'($nu.pid)(char newline)' | save --append '{}' }}])\n", shell_ready.display()),
    ).unwrap();
    server.start();
    let endpoint = server.endpoint();
    let mut connection =
        bmux_client::BmuxClient::connect(&endpoint, HANG_GUARD, "resurrection-test")
            .await
            .unwrap();
    let session = client::new_session_with_runtime(&mut connection, Some("recovery".into()))
        .await
        .unwrap()
        .unwrap();
    if shell {
        use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
        let grant = attach::attach_session(
            &mut connection,
            attach_runtime_commands::SessionSelector {
                id: Some(session.session_id),
                name: None,
            },
            true,
        )
        .await
        .unwrap()
        .unwrap();
        attach::attach_open(&mut connection, session.session_id, grant.token)
            .await
            .unwrap()
            .unwrap();
        let panes = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
            &mut connection,
            Some(session.session_id),
        )
        .await
        .unwrap()
        .unwrap();
        let pane = panes.panes[0].id;
        // Type into each shell only once it shows its prompt: the root shell,
        // then every nested one in turn.
        wait_for_shells(&shell_ready, 1, &server).await;
        for (index, nested_shell) in nested.iter().enumerate() {
            client::pane_direct_input(
                &mut connection,
                session.session_id,
                pane,
                format!("{nested_shell}\n").into_bytes(),
            )
            .await
            .unwrap()
            .unwrap();
            wait_for_shells(&shell_ready, index + 2, &server).await;
        }
        client::pane_direct_input(
            &mut connection,
            session.session_id,
            pane,
            format!(
                "{}'{}' '{}' '{}'\n",
                if nested.last() == Some(&"nu")
                    || (nested.is_empty() && shell_program.ends_with("/nu"))
                {
                    "^"
                } else {
                    ""
                },
                python,
                script.display(),
                result.display()
            )
            .into_bytes(),
        )
        .await
        .unwrap()
        .unwrap();
    } else {
        for index in 0..pane_count {
            let result = if index == 0 {
                result.clone()
            } else {
                server.root().join(format!("offers-{index}.jsonl"))
            };
            let _: pane_runtime_commands::PaneAck = client::launch_pane(
                &mut connection,
                session.session_id,
                None,
                "horizontal".into(),
                50,
                None,
                python.clone(),
                vec![
                    script.to_string_lossy().into_owned(),
                    result.to_string_lossy().into_owned(),
                ],
                Some(server.root().to_string_lossy().into_owned()),
            )
            .await
            .unwrap()
            .unwrap();
        }
    }
    let results = (0..pane_count)
        .map(|index| {
            if index == 0 {
                result.clone()
            } else {
                server.root().join(format!("offers-{index}.jsonl"))
            }
        })
        .collect::<Vec<_>>();
    for result in &results {
        wait_for(result, "committed", &server).await;
    }
    assert!(
        !server.server_output().contains("shell callback rejected"),
        "shell startup rejected a lifecycle callback: {}",
        server.server_output()
    );
    if shell {
        // Application selection commits over a different socket from shell
        // metadata. Do not snapshot until both authorities observed the launch.
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let panes = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
                &mut connection,
                Some(session.session_id),
            )
            .await
            .unwrap()
            .unwrap();
            if panes.panes.iter().any(|pane| {
                pane.active_command.as_deref().is_some_and(|command| {
                    if !nested.is_empty() {
                        command == nested[0]
                    } else {
                        command.contains(&script.to_string_lossy().to_string())
                    }
                })
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shell launch metadata missing before snapshot: {panes:?}; {}",
                server.server_output()
            );
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let before = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
        &mut connection,
        Some(session.session_id),
    )
    .await
    .unwrap()
    .unwrap();
    let before_layout = layout_root(&mut connection, session.session_id).await;
    drop(connection);
    for restart in 1..=restarts {
        if abrupt {
            // Selection acknowledgements fence the application checkpoint, not
            // the layout snapshot. Commit both before deliberately losing the daemon.
            let saved = server.run(&["server", "save"]);
            assert!(saved.status.success(), "snapshot failed: {saved:?}");
            server.restart();
        } else {
            server.stop();
            server.start();
        }
        for result in &results {
            wait_for_restores(result, restart, &server).await;
        }
        let mut connection =
            bmux_client::BmuxClient::connect(&endpoint, HANG_GUARD, "resurrection-layout-test")
                .await
                .unwrap();
        assert_eq!(
            layout_root(&mut connection, session.session_id).await,
            before_layout,
            "restart changed the pane split layout"
        );
        let after = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
            &mut connection,
            Some(session.session_id),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            before.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
            after.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
            "restart changed pane identities or ordering"
        );
    }
    if shell {
        manual_launch_after_restore(
            &endpoint,
            session.session_id,
            &python,
            &script,
            &result,
            &server,
            (
                nested.last() == Some(&"nu")
                    || (nested.is_empty() && shell_program.ends_with("/nu")),
                nested.first().copied(),
            ),
        )
        .await;
    }
    server.finish();
}

async fn manual_launch_after_restore(
    endpoint: &bmux_ipc::IpcEndpoint,
    session: switchy_uuid::Uuid,
    python: &str,
    script: &std::path::Path,
    result: &std::path::Path,
    server: &support::ServerEnv,
    shell: (bool, Option<&str>),
) {
    let (nushell, outer) = shell;
    use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
    use bmux_pane_runtime_plugin_api::pane_runtime_state::client as state;
    let mut connection =
        bmux_client::BmuxClient::connect(endpoint, HANG_GUARD, "manual-launch-test")
            .await
            .unwrap();
    let grant = attach::attach_session(
        &mut connection,
        attach_runtime_commands::SessionSelector {
            id: Some(session),
            name: None,
        },
        true,
    )
    .await
    .unwrap()
    .unwrap();
    attach::attach_open(&mut connection, session, grant.token)
        .await
        .unwrap()
        .unwrap();
    let pane = state::list_panes(&mut connection, Some(session))
        .await
        .unwrap()
        .unwrap()
        .panes[0]
        .id;
    client::pane_direct_input(&mut connection, session, pane, vec![3])
        .await
        .unwrap()
        .unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let panes = state::list_panes(&mut connection, Some(session))
            .await
            .unwrap()
            .unwrap();
        let outer_command = panes.panes[0].active_command.as_deref();
        let nested_prompt = if outer.is_some() {
            let path = server
                .state_dir
                .join("application-resurrection")
                .join(format!("{pane}.json"));
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|mut checkpoint| {
                    while let Some(child) = checkpoint["commands"]
                        .as_array()
                        .and_then(|items| items.first())
                    {
                        checkpoint = child["checkpoint"].clone();
                    }
                    checkpoint["descriptor"].is_null()
                })
        } else {
            outer_command.is_none()
        };
        if nested_prompt && (outer_command.is_none() || (outer.is_some() && outer_command == outer))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restored application did not return to prompt"
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
    let manual_result = result.with_extension("manual.jsonl");
    client::pane_direct_input(
        &mut connection,
        session,
        pane,
        format!(
            "{}'{python}' '{}' '{}'\n",
            if nushell { "^" } else { "" },
            script.display(),
            manual_result.display()
        )
        .into_bytes(),
    )
    .await
    .unwrap()
    .unwrap();
    wait_for(&manual_result, "committed", server).await;
    let text = std::fs::read_to_string(manual_result).unwrap();
    let welcome: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert!(
        welcome["restore"].is_null(),
        "manual invocation consumed stale restoration offer: {welcome}"
    );
}

/// Types `line` into the session's only pane.
async fn type_line(endpoint: &bmux_ipc::IpcEndpoint, session: switchy_uuid::Uuid, line: &str) {
    let mut connection = bmux_client::BmuxClient::connect(endpoint, HANG_GUARD, "typing-test")
        .await
        .unwrap();
    // Input needs an attached client.
    layout_root(&mut connection, session).await;
    let panes = bmux_pane_runtime_plugin_api::pane_runtime_state::client::list_panes(
        &mut connection,
        Some(session),
    )
    .await
    .unwrap()
    .unwrap();
    client::pane_direct_input(
        &mut connection,
        session,
        panes.panes[0].id,
        format!("{line}\n").into_bytes(),
    )
    .await
    .unwrap()
    .unwrap();
}

/// The saved command and invocation of the only pane.
fn saved_pane(server: &support::ServerEnv) -> Option<(String, String)> {
    let file = std::fs::read(server.data_dir.join("runtime/bmux-snapshot-v1.json")).ok()?;
    let file: serde_json::Value = serde_json::from_slice(&file).ok()?;
    file["sections"].as_array()?.iter().find_map(|section| {
        let bytes: Vec<u8> = serde_json::from_value(section["bytes"].clone()).ok()?;
        let payload: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let pane = &payload["sessions"][0]["panes"][0];
        Some((
            pane["active_command"].as_str()?.to_owned(),
            pane["execution_token"].as_str()?.to_owned(),
        ))
    })
}

/// Killed after a command ended and before that was saved, the server starts the pane's shell
/// again, and nothing in it: not the command, which would do its work twice.
#[switchy_async::test]
async fn a_command_that_ended_before_a_kill_does_not_run_again() {
    for shell in ["bash", "zsh", "fish"] {
        let mut server = support::ServerEnv::new("application-resurrection");
        server.isolate_shell_config();
        server.share_shell_callback_images();
        let ready = record_prompts(&server);
        server.write_config(&format!(
            "[general]\ndefault_shell = '{}'\n",
            support::shell_path(shell)
        ));
        let [job, runs, may_end] =
            ["job.sh", "runs", "may-end"].map(|name| server.root().join(name));
        std::fs::write(
            &job,
            format!(
                "echo ran >> '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                runs.display(),
                may_end.display()
            ),
        )
        .unwrap();
        server.start();
        let endpoint = server.endpoint();
        let mut connection = bmux_client::BmuxClient::connect(&endpoint, HANG_GUARD, "ended-test")
            .await
            .unwrap();
        let session = client::new_session_with_runtime(&mut connection, Some("ended".into()))
            .await
            .unwrap()
            .unwrap()
            .session_id;
        drop(connection);
        wait_for_shells(&ready, 1, &server).await;
        type_line(&endpoint, session, &format!("sh '{}'", job.display())).await;
        let deadline = Instant::now() + HANG_GUARD;
        let running = loop {
            if let Some((command, invocation)) = saved_pane(&server) {
                assert!(command.contains("job.sh"), "{shell}: {command}");
                break invocation;
            }
            assert!(
                Instant::now() < deadline,
                "{shell}: the command was never saved"
            );
            switchy_async::time::sleep(Duration::from_millis(25)).await;
        };
        let snapshot = server.data_dir.join("runtime/bmux-snapshot-v1.json");
        let while_it_ran = std::fs::read(&snapshot).unwrap();

        // It ends, which is recorded at once, and saved with the panes a moment later.
        std::fs::write(&may_end, "").unwrap();
        let records = server.state_dir.join("application-resurrection");
        // Not the file that is about to replace it: that is empty at first.
        let record = || {
            std::fs::read_dir(&records)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "json")
                })
                .map(|path| std::fs::read_to_string(path).unwrap())
                .unwrap()
        };
        while record().contains(&running) {
            assert!(
                Instant::now() < deadline,
                "{shell}: the command never ended"
            );
            switchy_async::time::sleep(Duration::from_millis(25)).await;
        }
        // Twice: a second kill right after the first restart changes nothing.
        for start in 1..=2 {
            server.kill();
            std::fs::write(&snapshot, &while_it_ran).unwrap();
            server.start();
            wait_for_shells(&ready, start + 1, &server).await;
            let alive = server.root().join(format!("alive-{start}"));
            type_line(
                &endpoint,
                session,
                &format!("echo yes > '{}'", alive.display()),
            )
            .await;
            wait_for(&alive, "yes", &server).await;
            let output = server.server_output();
            assert!(output.contains("not run again"), "{shell}: {output}");
            assert!(!output.contains("failed to start"), "{shell}: {output}");
        }
        let aside = std::fs::read_dir(records.join("set-aside")).unwrap();
        assert_eq!(aside.count(), 1, "{shell}");
        // Once that is saved, the pane is like any other.
        while saved_pane(&server).is_some() {
            assert!(
                Instant::now() < deadline,
                "{shell}: the shell was never saved"
            );
            switchy_async::time::sleep(Duration::from_millis(25)).await;
        }
        server.restart();
        wait_for_shells(&ready, 4, &server).await;
        assert!(!server.server_output().contains("not run again"), "{shell}");
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "ran\n", "{shell}");
        server.finish();
    }
}
