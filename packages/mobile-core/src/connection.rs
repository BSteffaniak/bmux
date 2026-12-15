//! Saved hosts, pairing and reachability checks for one app. Terminals are
//! [`crate::NativeTerminalView`]s, which run the full attach client.

use crate::error::{MobileCoreError, Result};
use crate::paired_host::{
    PairedHost, PairedHostStore, PairingLinkInfo, PairingRequest, PairingState, runtime,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use switchy_uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionRequest {
    /// Alias of a saved paired host.
    pub host: String,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionState {
    pub id: Uuid,
    pub host: String,
    pub status: ConnectionStatus,
    pub session: Option<String>,
    pub last_error: Option<String>,
}

/// Checks that a saved host answers and still accepts this device.
pub trait HostProbe: Send + Sync {
    /// # Errors
    ///
    /// Returns an error if the host is unknown, unreachable, or refuses this
    /// device.
    fn probe(&self, host: &str) -> Result<()>;
}

/// Dials the saved host and completes the `Hello` handshake.
struct DialProbe(Arc<PairedHostStore>);

impl HostProbe for DialProbe {
    fn probe(&self, host: &str) -> Result<()> {
        // Dropping the client and its use closes the connection again.
        runtime().block_on(self.0.open_client(host)).map(drop)
    }
}

pub struct ConnectionManager {
    hosts: Arc<PairedHostStore>,
    connections: BTreeMap<Uuid, ConnectionState>,
    probe: Arc<dyn HostProbe>,
}

impl ConnectionManager {
    /// A manager whose saved hosts and device key live under `storage_root`,
    /// an app-private directory.
    #[must_use]
    pub fn new(storage_root: &Path) -> Self {
        let hosts = Arc::new(PairedHostStore::new(storage_root));
        let probe = Arc::new(DialProbe(Arc::clone(&hosts)));
        Self::with_parts(hosts, probe)
    }

    /// A manager with its own reachability check (tests use a fake one).
    #[must_use]
    pub fn with_probe(storage_root: &Path, probe: Arc<dyn HostProbe>) -> Self {
        Self::with_parts(Arc::new(PairedHostStore::new(storage_root)), probe)
    }

    fn with_parts(hosts: Arc<PairedHostStore>, probe: Arc<dyn HostProbe>) -> Self {
        Self {
            hosts,
            connections: BTreeMap::new(),
            probe,
        }
    }

    /// The saved hosts, shared with views that open their own attachments.
    #[must_use]
    pub fn hosts(&self) -> Arc<PairedHostStore> {
        Arc::clone(&self.hosts)
    }

    /// Every saved paired host.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostStore`] when the saved hosts cannot be read.
    pub fn list_hosts(&self) -> Result<Vec<PairedHost>> {
        self.hosts.list()
    }

    /// Rename a saved host.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostNotFound`] for an unknown alias and
    /// [`MobileCoreError::HostStore`] for an invalid or taken new alias.
    pub fn rename_host(&mut self, old: &str, new: &str) -> Result<PairedHost> {
        self.hosts.rename(old, new)
    }

    /// Forget a saved host on this device.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostNotFound`] for an unknown alias.
    pub fn forget_host(&mut self, alias: &str) -> Result<()> {
        self.hosts.forget(alias)
    }

    /// Read a pairing link without dialing: the host key it pins and the
    /// alias that host is saved under here.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::InvalidPairingLink`] for a malformed link.
    pub fn inspect_pairing_link(&self, link: &str) -> Result<PairingLinkInfo> {
        self.hosts.inspect_link(link)
    }

    /// Start pairing with the host whose `bmux-pair:` link is in `request`.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::InvalidPairingLink`] for a malformed link.
    pub fn start_pairing(&self, request: PairingRequest) -> Result<PairingState> {
        self.hosts.start_pairing(request)
    }

    /// The progress of a pairing.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::PairingNotFound`] for an unknown pairing.
    pub fn pairing_state(&self, pairing_id: Uuid) -> Result<PairingState> {
        self.hosts.pairing_state(pairing_id)
    }

    /// Cancel a pairing in progress.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::PairingNotFound`] for an unknown pairing.
    pub fn cancel_pairing(&self, pairing_id: Uuid) -> Result<PairingState> {
        self.hosts.cancel_pairing(pairing_id)
    }

    /// Check a saved host: dial it over the shared QUIC connection and complete
    /// the `Hello` handshake, which proves the host still accepts this device.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostNotFound`] for an unknown alias and
    /// [`MobileCoreError::ConnectionFailed`] when the host is unreachable or
    /// refuses this device. The failed state stays queryable.
    pub fn connect(&mut self, request: ConnectionRequest) -> Result<ConnectionState> {
        let mut state = ConnectionState {
            id: Uuid::new_v4(),
            host: request.host,
            status: ConnectionStatus::Connecting,
            session: request.session,
            last_error: None,
        };
        let probed = self.probe.probe(&state.host);
        match &probed {
            Ok(()) => state.status = ConnectionStatus::Connected,
            Err(error) => {
                state.status = ConnectionStatus::Failed;
                state.last_error = Some(error.to_string());
            }
        }
        self.connections.insert(state.id, state.clone());
        probed.map(|()| state)
    }

    /// The state of a connection.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::ConnectionNotActive`] when the connection id is unknown.
    pub fn connection_state(&self, connection_id: Uuid) -> Result<ConnectionState> {
        self.connections
            .get(&connection_id)
            .cloned()
            .ok_or_else(|| MobileCoreError::ConnectionNotActive(connection_id.to_string()))
    }

    /// Transition an active connection to `disconnected`.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::ConnectionNotActive`] when the connection id is unknown.
    pub fn disconnect(&mut self, connection_id: Uuid) -> Result<ConnectionState> {
        let state = self
            .connections
            .get_mut(&connection_id)
            .ok_or_else(|| MobileCoreError::ConnectionNotActive(connection_id.to_string()))?;
        state.status = ConnectionStatus::Disconnected;
        Ok(state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every host answers except `offline`.
    struct FakeProbe;

    impl HostProbe for FakeProbe {
        fn probe(&self, host: &str) -> Result<()> {
            if host == "offline" {
                Err(MobileCoreError::ConnectionFailed("host offline".into()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn connect_reports_reachable_and_failed_hosts() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary storage root");
        let mut manager = ConnectionManager::with_probe(root.path(), Arc::new(FakeProbe));
        let connected = manager
            .connect(ConnectionRequest {
                host: "desktop".to_string(),
                session: Some("main".to_string()),
            })
            .expect("a reachable host connects");
        assert_eq!(connected.status, ConnectionStatus::Connected);
        assert_eq!(connected.host, "desktop");
        assert_eq!(
            manager
                .disconnect(connected.id)
                .expect("disconnect a known connection")
                .status,
            ConnectionStatus::Disconnected
        );

        let failed = manager.connect(ConnectionRequest {
            host: "offline".to_string(),
            session: None,
        });
        assert!(matches!(failed, Err(MobileCoreError::ConnectionFailed(_))));
        assert!(matches!(
            manager.disconnect(Uuid::new_v4()),
            Err(MobileCoreError::ConnectionNotActive(_))
        ));
    }

    #[test]
    fn the_real_probe_rejects_hosts_that_were_never_paired() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary storage root");
        let mut manager = ConnectionManager::new(root.path());
        assert_eq!(manager.list_hosts().expect("list saved hosts"), Vec::new());
        assert_eq!(
            manager.connect(ConnectionRequest {
                host: "desktop".to_string(),
                session: None,
            }),
            Err(MobileCoreError::HostNotFound("desktop".to_string()))
        );
        assert_eq!(
            manager.forget_host("desktop"),
            Err(MobileCoreError::HostNotFound("desktop".to_string()))
        );
    }
}
