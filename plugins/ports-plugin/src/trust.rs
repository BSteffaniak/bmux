//! `bmux ports trust`: make browsers on this machine trust the gateway's
//! HTTPS certificates, by trusting the runtime's local CA once.
//!
//! On macOS the CA is added to the login keychain as a trusted root for this
//! user (`security add-trusted-cert`), which asks for the user's password;
//! Safari, Chrome and other browsers that use the system's trust store then
//! accept `https://<app>.localhost`. Elsewhere, and with `--print`, the
//! command prints where the CA's certificate is and how to trust it. Firefox
//! keeps its own store: import the same file in its certificate settings.
//!
//! The CA is constrained to names under `localhost` (see
//! [`bmux_ports_tls`]), so trusting it vouches for nothing else.
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::prelude::NativeCommandContext;
use std::path::{Path, PathBuf};

/// Where a runtime keeps its CA: `<state_dir>/ports/ca`.
pub fn authority_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("ports").join("ca")
}

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

/// Print how to trust `certificate` on systems this command can't change.
fn print_instructions(certificate: &Path) {
    let path = certificate.display();
    println!("the gateway's CA certificate: {path}");
    println!();
    println!("trust it for HTTPS apps on this machine:");
    println!(
        "  macOS:   security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db {path}"
    );
    println!(
        "  Debian, Ubuntu:  sudo cp {path} /usr/local/share/ca-certificates/bmux-ports.crt && sudo update-ca-certificates"
    );
    println!(
        "  Fedora:  sudo cp {path} /etc/pki/ca-trust/source/anchors/bmux-ports.pem && sudo update-ca-trust"
    );
    println!(
        "  Chrome on Linux:  certutil -d sql:$HOME/.pki/nssdb -A -t C,, -n bmux-ports -i {path}"
    );
    println!(
        "  Firefox: Settings > Privacy & Security > Certificates > View Certificates > Authorities > Import"
    );
}

pub fn trust(context: &NativeCommandContext) -> author::Result<i32> {
    let state_dir = PathBuf::from(&context.connection.state_dir);
    let authority = bmux_ports_tls::Authority::load_or_create(&authority_dir(&state_dir))
        .map_err(|error| failed("the gateway's CA", error))?;
    let certificate = authority.certificate_path();
    let print = context
        .arguments
        .iter()
        .any(|argument| argument == "--print");
    if print || !cfg!(target_os = "macos") {
        print_instructions(&certificate);
        return Ok(0);
    }
    let keychain = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Keychains/login.keychain-db"))
        .ok_or_else(|| failed("trust", "HOME is not set"))?;
    println!(
        "trusting {} in your login keychain (macOS asks for your password)",
        certificate.display()
    );
    let status = std::process::Command::new("security")
        .arg("add-trusted-cert")
        .args(["-r", "trustRoot", "-k"])
        .arg(&keychain)
        .arg(&certificate)
        .status()
        .map_err(|error| failed("run security", error))?;
    if status.success() {
        println!(
            "trusted: https://<app>.localhost URLs now verify in browsers that use the system's store"
        );
        println!(
            "(Firefox keeps its own: import {} there)",
            certificate.display()
        );
        Ok(0)
    } else {
        eprintln!("security add-trusted-cert failed; nothing changed");
        Ok(status.code().unwrap_or(1))
    }
}
