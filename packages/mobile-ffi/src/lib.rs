#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! FFI-facing facade for bmux mobile-core.

use bmux_mobile_core::{
    ConnectionManager, ConnectionRequest, ConnectionState, ConnectionStatus, MobileCoreError,
    PairedHost, PairedHostRole, PairingLinkInfo, PairingRequest, PairingState, PairingStatus,
};
use std::path::Path;
use std::sync::{Arc, Mutex};
use switchy_error_derive::Error;
use switchy_uuid::Uuid;

uniffi::setup_scaffolding!();

mod agents;
mod native_view;
pub use agents::{AgentAlertFfi, AgentAlertKindFfi};
pub use native_view::{
    NativeClipboardFfi, NativeKeyFfi, NativeModifiersFfi, NativePointerActionFfi, NativeTabFfi,
    NativeTerminalViewFfi, NativeViewSnapshotFfi, NativeViewStatusFfi,
};

#[derive(Debug, Error, uniffi::Error)]
pub enum MobileFfiError {
    #[error("invalid pairing link: {0}")]
    InvalidPairingLink(String),
    #[error("pairing {0} not found")]
    PairingNotFound(String),
    #[error("no saved host named '{0}'")]
    HostNotFound(String),
    #[error("saved hosts: {0}")]
    HostStore(String),
    #[error("{0}")]
    ConnectionFailed(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("connection {0} is not active")]
    ConnectionNotActive(String),
    #[error("invalid terminal size rows={rows}, cols={cols}")]
    InvalidTerminalSize { rows: u16, cols: u16 },
    #[error("terminal backend failure: {0}")]
    TerminalBackendFailure(String),
}

impl From<MobileCoreError> for MobileFfiError {
    fn from(value: MobileCoreError) -> Self {
        match value {
            MobileCoreError::InvalidPairingLink(message) => Self::InvalidPairingLink(message),
            MobileCoreError::PairingNotFound(message) => Self::PairingNotFound(message),
            MobileCoreError::HostNotFound(message) => Self::HostNotFound(message),
            MobileCoreError::HostStore(message) => Self::HostStore(message),
            MobileCoreError::ConnectionFailed(message) => Self::ConnectionFailed(message),
            MobileCoreError::InvalidArgument(message) => Self::InvalidArgument(message),
            MobileCoreError::ConnectionNotActive(message) => Self::ConnectionNotActive(message),
            MobileCoreError::InvalidTerminalSize { rows, cols } => {
                Self::InvalidTerminalSize { rows, cols }
            }
            MobileCoreError::TerminalBackendFailure(message) => {
                Self::TerminalBackendFailure(message)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PairedHostRoleFfi {
    Full,
    ViewOnly,
}

/// A saved paired host. It carries no secret.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PairedHostFfi {
    pub alias: String,
    /// The pinned host key (Iroh endpoint id).
    pub host_key: String,
    /// The role granted at pairing; the host enforces the current one.
    pub role: Option<PairedHostRoleFfi>,
    /// `direct` or `relay`, from the last connection.
    pub last_path: Option<String>,
}

/// What a pairing link names, read without dialing. `link` is the secret
/// link itself (in its `bmux-pair:` form): pass it to `start_pairing`, and
/// never log it.
#[derive(Clone, uniffi::Record)]
pub struct PairingLinkInfoFfi {
    pub link: String,
    /// The host key the link pins; `bmux remote pair` prints its first 12
    /// characters.
    pub host_key: String,
    /// The alias this device already saved that host under, if any.
    pub saved_alias: Option<String>,
}

impl std::fmt::Debug for PairingLinkInfoFfi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingLinkInfoFfi")
            .field("link", &"[redacted]")
            .field("host_key", &self.host_key)
            .field("saved_alias", &self.saved_alias)
            .finish()
    }
}

fn map_pairing_link_info(value: PairingLinkInfo) -> PairingLinkInfoFfi {
    PairingLinkInfoFfi {
        link: value.link,
        host_key: value.host_key,
        saved_alias: value.saved_alias,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PairingStatusFfi {
    Connecting,
    AwaitingApproval,
    Paired,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PairingStateFfi {
    pub id: String,
    pub status: PairingStatusFfi,
    /// The phrase both devices show while the host owner decides.
    pub phrase: Option<String>,
    /// The saved host, once paired.
    pub host: Option<PairedHostFfi>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum ConnectionStatusFfi {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
    Failed,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ConnectionStateFfi {
    pub id: String,
    pub host: String,
    pub status: ConnectionStatusFfi,
    pub session: Option<String>,
    pub last_error: Option<String>,
}

const fn map_role(value: PairedHostRole) -> PairedHostRoleFfi {
    match value {
        PairedHostRole::Full => PairedHostRoleFfi::Full,
        PairedHostRole::ViewOnly => PairedHostRoleFfi::ViewOnly,
    }
}

fn map_paired_host(value: PairedHost) -> PairedHostFfi {
    PairedHostFfi {
        alias: value.alias,
        host_key: value.host_key,
        role: value.role.map(map_role),
        last_path: value.last_path,
    }
}

const fn map_pairing_status(value: PairingStatus) -> PairingStatusFfi {
    match value {
        PairingStatus::Connecting => PairingStatusFfi::Connecting,
        PairingStatus::AwaitingApproval => PairingStatusFfi::AwaitingApproval,
        PairingStatus::Paired => PairingStatusFfi::Paired,
        PairingStatus::Failed => PairingStatusFfi::Failed,
        PairingStatus::Cancelled => PairingStatusFfi::Cancelled,
    }
}

fn map_pairing_state(value: PairingState) -> PairingStateFfi {
    PairingStateFfi {
        id: value.id.to_string(),
        status: map_pairing_status(value.status),
        phrase: value.phrase,
        host: value.host.map(map_paired_host),
        error: value.error,
    }
}

const fn map_connection_status(value: ConnectionStatus) -> ConnectionStatusFfi {
    match value {
        ConnectionStatus::Connecting => ConnectionStatusFfi::Connecting,
        ConnectionStatus::Connected => ConnectionStatusFfi::Connected,
        ConnectionStatus::Reconnecting => ConnectionStatusFfi::Reconnecting,
        ConnectionStatus::Disconnected => ConnectionStatusFfi::Disconnected,
        ConnectionStatus::Failed => ConnectionStatusFfi::Failed,
    }
}

fn map_connection_state(value: ConnectionState) -> ConnectionStateFfi {
    ConnectionStateFfi {
        id: value.id.to_string(),
        host: value.host,
        status: map_connection_status(value.status),
        session: value.session,
        last_error: value.last_error,
    }
}

fn parse_id(value: &str, error: impl FnOnce(String) -> MobileCoreError) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| error(value.to_string()))
}

#[derive(Clone)]
pub struct MobileApi {
    manager: Arc<Mutex<ConnectionManager>>,
    storage_root: std::path::PathBuf,
    /// Each watched host's agents, as last seen.
    agent_watchers: Arc<Mutex<std::collections::BTreeMap<String, bmux_mobile_core::AgentWatcher>>>,
}

impl MobileApi {
    /// An API whose device key and saved hosts live under `storage_root`, an
    /// app-private directory.
    #[must_use]
    pub fn new(storage_root: &Path) -> Self {
        Self::with_manager(ConnectionManager::new(storage_root), storage_root)
    }

    fn with_manager(manager: ConnectionManager, storage_root: &Path) -> Self {
        Self {
            manager: Arc::new(Mutex::new(manager)),
            storage_root: storage_root.to_path_buf(),
            agent_watchers: Arc::default(),
        }
    }

    /// A natively drawn attachment to saved host `host` (and `session` on it). It
    /// connects when the app hands it its first surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the manager is unavailable.
    pub fn open_native_terminal(
        &self,
        host: String,
        session: Option<String>,
        font_size: f32,
    ) -> Result<bmux_mobile_core::NativeTerminalView> {
        let hosts = self.lock_manager()?.hosts();
        Ok(bmux_mobile_core::NativeTerminalView::new(
            hosts,
            host,
            session,
            &self.storage_root,
            font_size,
        ))
    }

    /// List saved paired hosts.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostStore`] when the saved hosts cannot be read.
    pub fn list_hosts(&self) -> Result<Vec<PairedHost>> {
        self.lock_manager()?.list_hosts()
    }

    /// Rename a saved host.
    ///
    /// # Errors
    ///
    /// Returns host lookup and alias validation errors.
    pub fn rename_host(&self, alias: &str, new_alias: &str) -> Result<PairedHost> {
        self.lock_manager()?.rename_host(alias, new_alias)
    }

    /// Forget a saved host on this device.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::HostNotFound`] for an unknown alias.
    pub fn forget_host(&self, alias: &str) -> Result<()> {
        self.lock_manager()?.forget_host(alias)
    }

    /// Read a pairing link (`bmux-pair:` or its https form) without dialing.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::InvalidPairingLink`] for a malformed link.
    pub fn inspect_pairing_link(&self, link: &str) -> Result<PairingLinkInfo> {
        self.lock_manager()?.inspect_pairing_link(link)
    }

    /// Start pairing through a `bmux-pair:` link.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::InvalidPairingLink`] for a malformed link.
    pub fn start_pairing(
        &self,
        link: String,
        alias: Option<String>,
        device_name: String,
    ) -> Result<PairingState> {
        self.lock_manager()?.start_pairing(PairingRequest {
            link,
            alias,
            device_name,
        })
    }

    /// The progress of a pairing.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::PairingNotFound`] for an unknown pairing.
    pub fn pairing_state(&self, pairing_id: &str) -> Result<PairingState> {
        let pairing_id = parse_id(pairing_id, MobileCoreError::PairingNotFound)?;
        self.lock_manager()?.pairing_state(pairing_id)
    }

    /// Cancel a pairing in progress.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::PairingNotFound`] for an unknown pairing.
    pub fn cancel_pairing(&self, pairing_id: &str) -> Result<PairingState> {
        let pairing_id = parse_id(pairing_id, MobileCoreError::PairingNotFound)?;
        self.lock_manager()?.cancel_pairing(pairing_id)
    }

    /// Connect to a saved host: dial it and complete the handshake.
    ///
    /// # Errors
    ///
    /// Returns host lookup and connection errors.
    pub fn connect(&self, host: &str, session: Option<String>) -> Result<ConnectionState> {
        self.lock_manager()?.connect(ConnectionRequest {
            host: host.to_string(),
            session,
        })
    }

    /// Mark a connection as disconnected.
    ///
    /// # Errors
    ///
    /// Returns [`MobileCoreError::ConnectionNotActive`] when the id is invalid or missing.
    pub fn disconnect(&self, connection_id: &str) -> Result<ConnectionState> {
        let connection_id = parse_id(connection_id, MobileCoreError::ConnectionNotActive)?;
        self.lock_manager()?.disconnect(connection_id)
    }

    /// What changed for saved host `host`'s agents since the last call: agents
    /// that now need the user, and ones that finished. The first call per host
    /// only takes a baseline.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable.
    pub fn poll_agent_alerts(&self, host: &str) -> Result<Vec<bmux_mobile_core::AgentAlert>> {
        let hosts = self.lock_manager()?.hosts();
        let snapshot = bmux_mobile_core::agents::list_agents(&hosts, host)?;
        let mut watchers = self.agent_watchers.lock().map_err(|_| {
            MobileCoreError::ConnectionNotActive("agent watchers poisoned".to_string())
        })?;
        Ok(watchers
            .entry(host.to_owned())
            .or_default()
            .observe(&snapshot))
    }

    fn lock_manager(&self) -> Result<std::sync::MutexGuard<'_, ConnectionManager>> {
        self.manager.lock().map_err(|_| {
            MobileCoreError::ConnectionNotActive("mobile api manager poisoned".to_string())
        })
    }
}

#[derive(uniffi::Object)]
pub struct MobileApiFfi {
    inner: MobileApi,
}

#[uniffi::export]
// UniFFI generated bindings pass owned values for Rust String/Record inputs.
#[allow(clippy::needless_pass_by_value)]
impl MobileApiFfi {
    /// The API for one app. `storage_dir` is an app-private directory that
    /// holds this device's key and saved hosts; every instance in one app
    /// passes the same directory.
    #[uniffi::constructor]
    #[must_use]
    pub fn new(storage_dir: String) -> Self {
        Self {
            inner: MobileApi::new(Path::new(&storage_dir)),
        }
    }

    /// List saved paired hosts.
    ///
    /// # Errors
    ///
    /// Returns mapped saved-host read errors.
    pub fn list_hosts(&self) -> std::result::Result<Vec<PairedHostFfi>, MobileFfiError> {
        self.inner
            .list_hosts()
            .map(|hosts| hosts.into_iter().map(map_paired_host).collect())
            .map_err(MobileFfiError::from)
    }

    /// Rename a saved host.
    ///
    /// # Errors
    ///
    /// Returns mapped host lookup and alias validation errors.
    pub fn rename_host(
        &self,
        alias: String,
        new_alias: String,
    ) -> std::result::Result<PairedHostFfi, MobileFfiError> {
        self.inner
            .rename_host(&alias, &new_alias)
            .map(map_paired_host)
            .map_err(MobileFfiError::from)
    }

    /// Forget a saved host on this device. The host keeps listing the device
    /// until its owner runs `bmux remote revoke`.
    ///
    /// # Errors
    ///
    /// Returns a mapped host lookup error.
    pub fn forget_host(&self, alias: String) -> std::result::Result<(), MobileFfiError> {
        self.inner.forget_host(&alias).map_err(MobileFfiError::from)
    }

    /// Read a pairing link (`bmux-pair:` or its https form, as a scanned
    /// code or another app hands it) without dialing: the host key it pins,
    /// to show before pairing, and the link to pair with.
    ///
    /// # Errors
    ///
    /// Returns a mapped link validation error.
    pub fn inspect_pairing_link(
        &self,
        link: String,
    ) -> std::result::Result<PairingLinkInfoFfi, MobileFfiError> {
        self.inner
            .inspect_pairing_link(&link)
            .map(map_pairing_link_info)
            .map_err(MobileFfiError::from)
    }

    /// Start pairing through the `bmux-pair:` link `bmux remote pair` printed
    /// on the host. Poll [`Self::pairing_state`] for the phrase and outcome.
    ///
    /// # Errors
    ///
    /// Returns mapped link and alias validation errors.
    pub fn start_pairing(
        &self,
        link: String,
        alias: Option<String>,
        device_name: String,
    ) -> std::result::Result<PairingStateFfi, MobileFfiError> {
        self.inner
            .start_pairing(link, alias, device_name)
            .map(map_pairing_state)
            .map_err(MobileFfiError::from)
    }

    /// The progress of a pairing.
    ///
    /// # Errors
    ///
    /// Returns a mapped pairing lookup error.
    pub fn pairing_state(
        &self,
        pairing_id: String,
    ) -> std::result::Result<PairingStateFfi, MobileFfiError> {
        self.inner
            .pairing_state(&pairing_id)
            .map(map_pairing_state)
            .map_err(MobileFfiError::from)
    }

    /// Cancel a pairing in progress.
    ///
    /// # Errors
    ///
    /// Returns a mapped pairing lookup error.
    pub fn cancel_pairing(
        &self,
        pairing_id: String,
    ) -> std::result::Result<PairingStateFfi, MobileFfiError> {
        self.inner
            .cancel_pairing(&pairing_id)
            .map(map_pairing_state)
            .map_err(MobileFfiError::from)
    }

    /// Connect to a saved host: dial it and complete the handshake.
    ///
    /// # Errors
    ///
    /// Returns mapped host lookup and connection errors.
    pub fn connect(
        &self,
        host: String,
        session: Option<String>,
    ) -> std::result::Result<ConnectionStateFfi, MobileFfiError> {
        self.inner
            .connect(&host, session)
            .map(map_connection_state)
            .map_err(MobileFfiError::from)
    }

    /// Mark a connection as disconnected.
    ///
    /// # Errors
    ///
    /// Returns mapped connection state errors from `mobile-core`.
    pub fn disconnect(
        &self,
        connection_id: String,
    ) -> std::result::Result<ConnectionStateFfi, MobileFfiError> {
        self.inner
            .disconnect(&connection_id)
            .map(map_connection_state)
            .map_err(MobileFfiError::from)
    }
}

pub type Result<T> = std::result::Result<T, MobileCoreError>;

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_mobile_core::{ConnectionManager, HostProbe};

    /// Every host answers.
    struct ReachableHosts;

    impl HostProbe for ReachableHosts {
        fn probe(&self, _host: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn ffi_pairing_rejects_malformed_links_and_unknown_ids() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary storage root");
        let api = MobileApiFfi::new(root.path().to_string_lossy().into_owned());
        assert!(api.list_hosts().expect("list saved hosts").is_empty());
        assert!(matches!(
            api.inspect_pairing_link("https://bmux.dev/p#zzzz".into()),
            Err(MobileFfiError::InvalidPairingLink(_))
        ));
        assert!(matches!(
            api.start_pairing("ssh://ops@prod:22".into(), None, "phone".into()),
            Err(MobileFfiError::InvalidPairingLink(_))
        ));
        assert!(matches!(
            api.pairing_state("not-a-uuid".into()),
            Err(MobileFfiError::PairingNotFound(_))
        ));
        assert!(matches!(
            api.cancel_pairing(Uuid::new_v4().to_string()),
            Err(MobileFfiError::PairingNotFound(_))
        ));
        assert!(matches!(
            api.connect("desktop".into(), None),
            Err(MobileFfiError::HostNotFound(_))
        ));
        assert!(matches!(
            api.forget_host("desktop".into()),
            Err(MobileFfiError::HostNotFound(_))
        ));
    }

    #[test]
    fn ffi_connect_reports_the_saved_host() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary storage root");
        let api = MobileApi::with_manager(
            ConnectionManager::with_probe(root.path(), Arc::new(ReachableHosts)),
            root.path(),
        );
        let state = api
            .connect("desktop", Some("main".to_string()))
            .expect("connection should work");
        assert_eq!(state.host, "desktop");
        assert_eq!(state.status, bmux_mobile_core::ConnectionStatus::Connected);
        let disconnected = api
            .disconnect(&state.id.to_string())
            .expect("disconnect should work");
        assert_eq!(
            disconnected.status,
            bmux_mobile_core::ConnectionStatus::Disconnected
        );
    }
}
