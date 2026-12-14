//! Trust between machines that another local authority already vouches for
//! (cluster membership), without a pairing ceremony: admit a peer's device on
//! this host, and save a peer as a host this machine connects to.
//!
//! Both sides derive the principal a device acts as from the device key, so a
//! host that admitted a peer and the peer that saved the host agree on it
//! without exchanging it. A host saved by hand keeps the principal its pairing
//! issued.
use crate::cli::CLIENT_PROFILE;
use crate::identity::DeviceKey;
use crate::known_hosts::{KnownHost, KnownHosts, valid_alias};
use bmux_error::{Context, Result, ensure};
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use switchy_uuid::Uuid;

/// How other machines reach and recognize this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportIdentity {
    pub host_key: String,
    pub device_key: String,
    pub addrs: Vec<SocketAddr>,
    pub relay: Option<String>,
    pub host_name: String,
}

/// A peer to save as a host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerHost {
    pub alias: String,
    pub host_key: String,
    pub addrs: Vec<SocketAddr>,
    pub relay: Option<String>,
}

/// The principal a peer device acts as on a host that admitted it: a version 8
/// UUID from the SHA-256 of the canonical device key.
#[must_use]
pub fn peer_principal(device_key: &str) -> Uuid {
    let mut input = b"bmux.connections.peer-principal.v1\0".to_vec();
    input.extend_from_slice(device_key.as_bytes());
    let digest = switchy_digest::sha256(&input);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// The canonical text of an Iroh public key, as the trust store and known
/// hosts record it.
///
/// # Errors
/// Fails when `key` is not a public key.
pub fn canonical_key(key: &str) -> Result<String> {
    bmux_plugin_sdk::rt::quic::PublicKey::from_str(key.trim())
        .map(|key| key.to_string())
        .map_err(|error| bmux_error::err!("{error}"))
}

/// A machine name usable as a saved-host alias (letters, digits, `-`, `_`).
#[must_use]
pub fn alias_from_host_name(name: &str) -> String {
    let cleaned: String = name
        .split('.')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    let cleaned = cleaned.trim_start_matches('-').to_owned();
    if valid_alias(&cleaned).is_ok() {
        cleaned
    } else {
        "host".to_owned()
    }
}

/// Save `peer` under its alias unless that alias already pins it. Returns
/// the saved host and whether it was newly saved.
///
/// # Errors
/// Fails on an invalid alias or key, an alias that pins a different host, or
/// a known-hosts write failure.
pub fn ensure_saved_host(state_dir: &Path, peer: PeerHost) -> Result<(KnownHost, bool)> {
    valid_alias(&peer.alias)?;
    let host_key = canonical_key(&peer.host_key).context("invalid host key")?;
    let hosts = KnownHosts::open(state_dir, CLIENT_PROFILE)?;
    let saved = hosts.list()?;
    if let Some(existing) = saved.get(&peer.alias) {
        ensure!(
            existing.host_key == host_key,
            "saved host '{}' is a different host; rename or forget it (`bmux remote rename|forget {}`)",
            peer.alias,
            peer.alias
        );
        return Ok((existing.clone(), false));
    }
    // The same host saved under another alias keeps the principal its host
    // issued; otherwise the host admitted this device as a peer.
    let principal = match saved.values().find(|host| host.host_key == host_key) {
        Some(host) => host.principal,
        None => peer_principal(
            &DeviceKey::load_or_create(state_dir, CLIENT_PROFILE)?
                .public()
                .to_string(),
        ),
    };
    let host = KnownHost {
        host_key,
        addrs: peer.addrs,
        // A member's relay hint is the member's to give: one this device may
        // not dial is dropped (its addresses still reach it).
        relay: crate::relay::allowed_relay_hint(peer.relay),
        principal,
        role: Some(crate::trust::Role::Full),
        last_path: None,
        last_runtime: None,
    };
    hosts.insert(&peer.alias, host.clone())?;
    Ok((host, true))
}

/// Forget `alias` only while it pins `host_key`.
///
/// # Errors
/// Fails on a known-hosts read or write failure.
pub fn forget_saved_host(state_dir: &Path, alias: &str, host_key: &str) -> Result<bool> {
    let Ok(host_key) = canonical_key(host_key) else {
        return Ok(false);
    };
    let hosts = KnownHosts::open(state_dir, CLIENT_PROFILE)?;
    match hosts.get(alias)? {
        Some(host) if host.host_key == host_key => {
            hosts.forget(alias)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> String {
        bmux_plugin_sdk::rt::quic::SecretKey::from_bytes(&[seed; 32])
            .public()
            .to_string()
    }

    #[test]
    fn peer_principal_is_a_stable_v8_uuid_per_key() {
        let a = peer_principal(&key(1));
        assert_eq!(a, peer_principal(&key(1)));
        assert_ne!(a, peer_principal(&key(2)));
        assert_eq!(a.get_version_num(), 8);
    }

    #[test]
    fn host_names_become_valid_aliases() {
        assert_eq!(
            alias_from_host_name("Bradens-MacBook.local"),
            "Bradens-MacBook"
        );
        assert_eq!(alias_from_host_name("my box"), "mybox");
        assert_eq!(alias_from_host_name("..."), "host");
        assert_eq!(alias_from_host_name(""), "host");
    }

    #[test]
    fn ensure_saved_host_saves_once_reuses_principals_and_refuses_conflicts() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let dir = root.path();
        let peer = |alias: &str, seed| PeerHost {
            alias: alias.to_owned(),
            host_key: key(seed),
            addrs: vec!["127.0.0.1:4433".parse().expect("addr")],
            relay: None,
        };
        let (first, created) = ensure_saved_host(dir, peer("node-a", 1)).expect("save");
        assert!(created);
        let own = DeviceKey::load_or_create(dir, CLIENT_PROFILE)
            .expect("device key")
            .public()
            .to_string();
        assert_eq!(first.principal, peer_principal(&own));
        let (again, created) = ensure_saved_host(dir, peer("node-a", 1)).expect("again");
        assert!(!created);
        assert_eq!(again, first);
        let conflict = ensure_saved_host(dir, peer("node-a", 2)).expect_err("conflict");
        assert!(
            format!("{conflict:#}").contains("different host"),
            "{conflict:#}"
        );

        // The same host under a second alias keeps the principal it has.
        let hosts = KnownHosts::open(dir, CLIENT_PROFILE).expect("hosts");
        let mut manual = first;
        manual.host_key = key(3);
        manual.principal = Uuid::new_v4();
        hosts.insert("manual", manual.clone()).expect("insert");
        let (aliased, _) = ensure_saved_host(dir, peer("node-c", 3)).expect("alias");
        assert_eq!(aliased.principal, manual.principal);

        assert!(!forget_saved_host(dir, "node-a", &key(2)).expect("no-op"));
        assert!(forget_saved_host(dir, "node-a", &key(1)).expect("forget"));
        assert!(hosts.get("node-a").expect("read").is_none());
    }
}
