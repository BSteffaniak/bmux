//! `bmux js install` with the network of the program itself.
// Elsewhere the certificates of the system are not in files.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

/// Installs a package from `scheme`, which has nothing there, without any certificates. Returns
/// what it says.
fn install(name: &str, scheme: &str) -> String {
    let name = format!("bmux-js-install-{name}-{}", std::process::id());
    let directory = FixtureDir::create(&name).unwrap();
    let registry = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("{scheme}://{}", registry.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in registry.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            let request = BufReader::new(stream.try_clone().unwrap()).lines();
            let _ = request.map_while(Result::ok).find(String::is_empty);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let path = directory.path();
    let write = |name: &str, text: &str| std::fs::write(path.join(name), text).unwrap();
    std::fs::create_dir(path.join("home")).unwrap();
    std::fs::create_dir(path.join("project")).unwrap();
    write("none.pem", "");
    write("home/.npmrc", &format!("registry={address}/\n"));
    write(
        "project/package.json",
        r#"{ "name": "app", "version": "1.0.0", "dependencies": { "p": "1.0.0" } }"#,
    );
    write(
        "project/package-lock.json",
        &format!(
            r#"{{ "name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true, "packages": {{
                "": {{ "name": "app", "version": "1.0.0", "dependencies": {{ "p": "1.0.0" }} }},
                "node_modules/p": {{ "version": "1.0.0", "resolved": "{address}/p/-/p-1.0.0.tgz",
                    "integrity": "sha512-z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==" }}
            }} }}"#
        ),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .arg("install")
        .current_dir(path.join("project"))
        .stdin(Stdio::null())
        .env("HOME", path.join("home"))
        .env("XDG_CACHE_HOME", path.join("cache"))
        .env("SSL_CERT_FILE", path.join("none.pem"))
        .env_remove("SSL_CERT_DIR")
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("npm_config_registry")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    directory.remove().unwrap();
    text
}

/// Only what is fetched over https needs the certificates of the system.
#[test]
fn a_registry_without_https_needs_no_certificates() {
    let text = install("http", "http");
    assert!(text.contains("does not have p@1.0.0"), "{text}");
    let text = install("https", "https");
    assert!(text.contains("certificates"), "{text}");
}
