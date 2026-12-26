//! A server that keeps running while `bmux config set` changes its configuration.
#![cfg(unix)]
#[cfg(feature = "bundled-plugin-playbook")]
#[path = "support/drive.rs"]
mod drive;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use bmux_client::BmuxClient;
use bmux_ipc::InvokeServiceKind;
use bmux_plugin_sdk::host_points::host_plugin_settings;

const THEME: &str = "plugins.settings.\"bmux.theme\".theme";

async fn foreground(client: &mut BmuxClient) -> String {
    let request = bmux_plugin_sdk::encode_service_message(&()).expect("request");
    let response = client
        .invoke_service_raw(
            "bmux.theme.read",
            InvokeServiceKind::Query,
            "theme-state",
            "active-appearance",
            request,
        )
        .await
        .expect("appearance");
    let appearance: serde_json::Value =
        bmux_plugin_sdk::decode_service_message(&response).expect("appearance");
    appearance["foreground"].as_str().expect("color").to_owned()
}

async fn foreground_becomes(client: &mut BmuxClient, wanted: impl Fn(&str) -> bool) -> String {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        loop {
            let now = foreground(client).await;
            if wanted(&now) {
                return now;
            }
            switchy_async::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the configured theme")
}

#[switchy_async::test]
async fn config_set_reaches_a_running_server_and_all_its_clients() {
    let mut server = support::ServerEnv::new("live-config");
    server.write_config("# mine\n[plugins.settings.\"bmux.theme\"]\ntheme = \"minimal\"\n");
    server.start();
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let mut clients = Vec::new();
    for name in ["first", "second"] {
        let client = BmuxClient::connect(&endpoint, support::HANG_GUARD, name).await;
        clients.push(client.expect("connect"));
    }
    let minimal = foreground(&mut clients[0]).await;

    let set = |key: &str, value: &str| {
        let output = server.run(&["config", "set", key, value]);
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    assert_eq!(set(THEME, "hacker"), (true, String::new()));
    let hacker = foreground_becomes(&mut clients[0], |now| now != minimal).await;
    foreground_becomes(&mut clients[1], |now| now == hacker).await;

    // A value that no bmux would take is not written.
    let config = server.config_dir.join("bmux.toml");
    let before = std::fs::read_to_string(&config).expect("config");
    assert!(before.starts_with("# mine\n"));
    let (taken, message) = set("behavior.mouse.enabled", "sometimes");
    assert!(!taken);
    assert!(
        message.contains("behavior.mouse.enabled is not set, and")
            && message.contains("is unchanged, because bmux would not accept it"),
        "{message}"
    );
    assert!(!set("keybindings.global.alt+x", "no-such-action").0);
    assert_eq!(std::fs::read_to_string(&config).expect("config"), before);

    // A mistake made in an editor changes nothing either.
    std::fs::write(
        &config,
        before.replace("\"hacker\"", "\"minimal\"\nbroken ="),
    )
    .expect("save");
    switchy_async::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(foreground(&mut clients[0]).await, hacker);
    std::fs::write(&config, before.replace("hacker", "minimal")).expect("save");
    foreground_becomes(&mut clients[1], |now| now == minimal).await;

    // A plugin that refuses its settings keeps the ones it has, and the server says why.
    let refused = async |client: &mut BmuxClient, wanted: usize| {
        switchy_async::time::timeout(support::HANG_GUARD, async {
            loop {
                let refused = host_plugin_settings::client::refused(client)
                    .await
                    .expect("refused settings");
                if refused.len() == wanted {
                    return refused;
                }
                switchy_async::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the answer of the plugin")
    };
    std::fs::write(&config, before.replace("hacker", "hakcer")).expect("save");
    let reasons = refused(&mut clients[0], 1).await;
    assert_eq!(reasons[0].id, "bmux.theme");
    assert_eq!(reasons[0].reason, "theme not found: hakcer, mode-aware");
    assert_eq!(foreground(&mut clients[0]).await, minimal);
    std::fs::write(&config, &before).expect("save");
    refused(&mut clients[1], 0).await;
    foreground_becomes(&mut clients[1], |now| now == hacker).await;

    let (taken, message) = set("general.server_timeout", "4321");
    assert!(taken, "{message}");
    assert!(
        message.contains("general.server_timeout takes effect after bmux is restarted"),
        "{message}"
    );
    drop(clients);
    server.finish();
}

/// `bmux attach` in a terminal of `drive`, with exactly the environment of `server`'s commands.
#[cfg(feature = "bundled-plugin-playbook")]
fn attach(drive: &drive::Drive, server: &support::ServerEnv, session: &str) {
    let command = server.command(&["attach", session]);
    let mut words = ["start", "--name", "attach", "--size", "100x30"]
        .into_iter()
        .chain(["--timeout", "60", "--no-screen", "--", "env"])
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for (name, value) in command.get_envs() {
        let name = name.to_str().expect("name");
        if value.is_none() {
            words.extend(["-u".to_owned(), name.to_owned()]);
        }
    }
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            let (name, value) = (name.to_str().expect("name"), value.to_str().expect("value"));
            words.push(format!("{name}={value}"));
        }
    }
    words.push(command.get_program().to_str().expect("program").to_owned());
    words.extend(
        command
            .get_args()
            .map(|arg| arg.to_str().expect("argument").to_owned()),
    );
    let words = words.iter().map(String::as_str).collect::<Vec<_>>();
    drive.ok(&words, "start the attach client");
}

#[cfg(feature = "bundled-plugin-playbook")]
#[switchy_async::test]
async fn a_slot_follows_its_own_file_and_the_one_under_it() {
    let mut server = support::ServerEnv::new("live-slot");
    server.isolate_shell_config();
    let shared = server.root().join("home/.config/bmux");
    let own = server.root().join("slot");
    for dir in [&shared, &own] {
        std::fs::create_dir_all(dir).expect("directory");
    }
    let (base, own) = (shared.join("base.toml"), own.join("bmux.toml"));
    let theme = |name: &str| format!("[plugins.settings.\"bmux.theme\"]\ntheme = \"{name}\"\n");
    std::fs::write(&base, theme("minimal")).expect("save");
    // Not the slot's: nothing in it counts.
    server.write_config("[behavior]\nbroken =\n");
    let manifest = server.root().join("slots.toml");
    std::fs::write(
        &manifest,
        format!(
            "[slots.dev]\nbinary = {:?}\ninherit_base = true\nconfig_dir = {:?}\n",
            support::bmux_binary().display().to_string(),
            own.parent().expect("directory").display().to_string(),
        ),
    )
    .expect("save");
    server.slot_manifest = Some(manifest);
    server.start();
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let mut client = BmuxClient::connect(&endpoint, support::HANG_GUARD, "slot")
        .await
        .expect("connect");
    let minimal = foreground(&mut client).await;
    let session = "slotted";
    support::assert_success(&server.run(&["session", "new", session]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", session, "--name", "lifeboat"]),
        "create tab",
    );
    let drive = drive::Drive::new();
    attach(&drive, &server, session);
    let shows = |text: &str| {
        drive.ok(&["wait", "--text", text, "--timeout", "30"], text);
    };
    shows("lifeboat");

    // The slot's file does not exist yet, and wins over the shared one.
    support::assert_success(&server.run(&["config", "set", THEME, "hacker"]), "set");
    assert!(own.exists());
    let hacker = foreground_becomes(&mut client, |now| now != minimal).await;
    std::fs::write(&own, "[behavior.mouse]\nenabled = \"sometimes\"\n").expect("save");
    shows("config not applied: bmux.toml:2:");
    std::fs::write(&own, "").expect("save");
    foreground_becomes(&mut client, |now| now == minimal).await;
    std::fs::write(&base, format!("{}broken =\n", theme("hacker"))).expect("save");
    shows("config not applied: base.toml:3:");
    std::fs::write(&base, theme("hacker")).expect("save");
    foreground_becomes(&mut client, |now| now == hacker).await;
    drop((client, drive));
    server.finish();
}
