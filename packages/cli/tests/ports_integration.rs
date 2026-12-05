//! `bmux ports` against a real, isolated server: names given by hand outlive
//! the server, and `bmux ports run` hands the command its port and name.
#![cfg(all(unix, feature = "bundled-plugin-ports"))]

#[allow(dead_code)] // Shared process fixture; this target uses the server part.
mod support;

use support::ServerEnv;

/// A free loopback TCP port, for the gateway.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .expect("reserve a tcp port")
}

fn server(label: &str) -> ServerEnv {
    let env = ServerEnv::new(label);
    env.write_config(&format!(
        "[plugins.settings.\"bmux.ports\".gateway]\nport = {}\n",
        free_port()
    ));
    env
}

fn ok(env: &ServerEnv, args: &[&str]) -> String {
    let output = env.run(args);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "bmux {args:?} failed: {text}");
    text
}

/// The names `bmux ports list --json` shows.
fn names(env: &ServerEnv) -> Vec<String> {
    let listing: serde_json::Value =
        serde_json::from_str(&ok(env, &["ports", "list", "--json"])).expect("list is JSON");
    listing
        .as_array()
        .expect("list is an array")
        .iter()
        .filter_map(|endpoint| endpoint["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn exposed_names_outlive_the_server() {
    let mut env = server("ports-keep");
    env.start();
    ok(
        &env,
        &[
            "ports",
            "expose",
            "4999",
            "--name",
            "keepme",
            "--sharing",
            "local",
        ],
    );
    assert!(names(&env).contains(&"keepme".to_owned()));

    env.restart();
    assert!(names(&env).contains(&"keepme".to_owned()));

    // Unexposing is kept too.
    ok(&env, &["ports", "unexpose", "keepme"]);
    env.restart();
    assert!(!names(&env).contains(&"keepme".to_owned()));
    env.finish();
}

#[test]
fn run_gives_the_command_a_free_port_and_its_name() {
    let env = server("ports-run");
    let output = ok(
        &env,
        &[
            "ports",
            "run",
            "--name",
            "api",
            "--",
            "sh",
            "-c",
            "echo \"port=$PORT name=$BMUX_PORT_NAME\"",
        ],
    );
    let port: u16 = output
        .lines()
        .find_map(|line| line.strip_prefix("PORT="))
        .and_then(|port| port.trim().parse().ok())
        .unwrap_or_else(|| panic!("no PORT= line: {output}"));
    assert!(
        output.contains(&format!("port={port} name=api")),
        "{output}"
    );
    // The command's exit status is the command's.
    assert!(!env.run(&["ports", "run", "--", "false"]).status.success());
}
