//! Making this machine's browsers trust an [`crate::Authority`]'s CA, for
//! `bmux ports trust` and `bmux-ports trust`.
//!
//! On macOS the CA is added to the login keychain as a trusted root for this
//! user (`security add-trusted-cert`), which asks for the user's password;
//! Safari, Chrome and other browsers that use the system's trust store then
//! accept `https://<app>.localhost`. Elsewhere [`instructions`] say how. The
//! CA is constrained to names under `localhost`, so trusting it vouches for
//! nothing else.
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// How to trust the CA certificate at `certificate` on each system.
#[must_use]
pub fn instructions(certificate: &Path) -> String {
    let path = certificate.display();
    let mut text = String::new();
    let _ = writeln!(text, "the gateway's CA certificate: {path}");
    let _ = writeln!(text);
    let _ = writeln!(text, "trust it for HTTPS apps on this machine:");
    let _ = writeln!(
        text,
        "  macOS:   security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db {path}"
    );
    let _ = writeln!(
        text,
        "  Debian, Ubuntu:  sudo cp {path} /usr/local/share/ca-certificates/bmux-ports.crt && sudo update-ca-certificates"
    );
    let _ = writeln!(
        text,
        "  Fedora:  sudo cp {path} /etc/pki/ca-trust/source/anchors/bmux-ports.pem && sudo update-ca-trust"
    );
    let _ = writeln!(
        text,
        "  Chrome on Linux:  certutil -d sql:$HOME/.pki/nssdb -A -t C,, -n bmux-ports -i {path}"
    );
    let _ = write!(
        text,
        "  Firefox: Settings > Privacy & Security > Certificates > View Certificates > Authorities > Import"
    );
    text
}

/// Add the CA certificate at `certificate` to this user's macOS login
/// keychain as a trusted root, telling the user what happens. Returns
/// whether it was trusted.
///
/// # Errors
///
/// Fails when `HOME` is unset or `security` can't be run.
pub fn install(certificate: &Path) -> io::Result<bool> {
    let keychain = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Keychains/login.keychain-db"))
        .ok_or_else(|| io::Error::other("HOME is not set"))?;
    println!(
        "trusting {} in your login keychain (macOS asks for your password)",
        certificate.display()
    );
    let status = std::process::Command::new("security")
        .arg("add-trusted-cert")
        .args(["-r", "trustRoot", "-k"])
        .arg(&keychain)
        .arg(certificate)
        .status()?;
    if status.success() {
        println!(
            "trusted: https://<app>.localhost URLs now verify in browsers that use the system's store"
        );
        println!(
            "(Firefox keeps its own: import {} there)",
            certificate.display()
        );
    } else {
        eprintln!("security add-trusted-cert failed; nothing changed");
    }
    Ok(status.success())
}
