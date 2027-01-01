//! A server that cannot start says why and ends: what it had loaded by then does not keep its
//! process alive.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

/// Start a server that fails, and return what it said.
fn failed_start(server: &support::ServerEnv) -> String {
    let output = server.run(&["server", "start", "--foreground-internal"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "it does not start: {said}");
    // Its plugins' runtime would otherwise be waited for, for half a minute.
    assert!(
        !said.contains("retained runtime owner pin"),
        "it ends without waiting: {said}"
    );
    said
}

/// The plugins before the one that fails are active, those after it only loaded.
#[test]
fn a_plugin_that_does_not_activate_does_not_hold_back_the_end() {
    let server = support::ServerEnv::new("start-plugin-fails");
    // Where plugins keep their data.
    let storage = server.data_dir.join("plugin-storage");
    std::fs::create_dir_all(&server.data_dir).expect("create the data directory");
    std::fs::write(&storage, "not a directory").expect("block the plugins' storage");
    let said = failed_start(&server);
    assert!(said.contains("failed activating plugin"), "{said}");
}

/// Here every plugin is active when the start fails.
#[test]
fn active_plugins_do_not_hold_back_the_end_of_a_failed_start() {
    let server = support::ServerEnv::new("start-late-failure");
    std::fs::create_dir_all(server.runtime_dir.join("server-meta.json/taken"))
        .expect("block the server's metadata");
    let said = failed_start(&server);
    assert!(!said.contains("failed activating plugin"), "{said}");
}
