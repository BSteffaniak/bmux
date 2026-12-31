//! The saved-host transport connector (D1): `--target <alias>` for an alias in
//! this client's known hosts opens a `BmuxClient` on a stream of the shared
//! QUIC connection to that host.
use crate::CLIENT_PROFILE;
use crate::config::RemoteSettings;
use bmux_client::{BmuxClient, ClientError, TransportConnectFuture, TransportConnector};
use bmux_connections_plugin_api::saved_host_types::SavedHost;
use bmux_error::{Context, Result};
use bmux_ipc::compression_policy::ConnectionLocality;
use bmux_remote_transport::identity::{DeviceKey, HostKey};
use bmux_remote_transport::known_hosts::{KnownHost, KnownHosts, host_key_changed};
use bmux_remote_transport::pairings;
use bmux_remote_transport::transport::manager::{
    ClientTransport, ConnectionManager, HostRoute, Refused, refused,
};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct SavedHostConnector {
    paths: bmux_config::ConfigPaths,
}

/// Whether `error` is a host's refusal of this device (revoked, never paired).
fn refuses_device(error: &bmux_error::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<Refused>())
        .any(Refused::is_permanent)
}

impl SavedHostConnector {
    #[must_use]
    pub const fn new(paths: bmux_config::ConfigPaths) -> Self {
        Self { paths }
    }

    /// Whether this client has a known-hosts record at all.
    #[must_use]
    pub fn has_saved_hosts(&self) -> bool {
        // When nobody can tell whose they are, reading them says why.
        pairings::directory(&self.paths.state_dir).map_or(true, |state_dir| {
            let known = state_dir.join("connections").join("known-hosts");
            bmux_remote_transport::storage::exists(&known.join(format!("{CLIENT_PROFILE}.json")))
        })
    }

    pub fn saved(&self, alias: &str) -> Result<Option<KnownHost>> {
        // Never create client state just to answer `supports`.
        if !self.has_saved_hosts() {
            return Ok(None);
        }
        KnownHosts::open(&self.paths.state_dir, CLIENT_PROFILE)?.get(alias)
    }

    /// Every saved host, without creating client state when there is none.
    pub fn saved_hosts(&self) -> Result<Vec<SavedHost>> {
        if !self.has_saved_hosts() {
            return Ok(Vec::new());
        }
        Ok(KnownHosts::open(&self.paths.state_dir, CLIENT_PROFILE)?
            .list()?
            .into_iter()
            .map(|(alias, host)| SavedHost {
                alias,
                host_key: host.host_key,
                last_path: host.last_path,
            })
            .collect())
    }

    /// Open a client for saved host `alias`.
    pub async fn open(&self, alias: &str, client_name: &str) -> Result<BmuxClient> {
        let known = self
            .saved(alias)?
            .with_context(|| format!("no saved host named '{alias}'"))?;
        self.open_known(alias, known, client_name).await
    }

    /// Whether saved host `alias` answers that it does not accept this device
    /// (revoked, never paired); false when it accepts it, or did not answer.
    pub async fn refused_by(&self, alias: &str, client_name: &str) -> Result<bool> {
        let known = self
            .saved(alias)?
            .with_context(|| format!("no saved host named '{alias}'"))?;
        Ok(self
            .open_known(alias, known, client_name)
            .await
            .is_err_and(|error| refuses_device(&error)))
    }

    /// Whether saved host record `known` pins this machine's own host key.
    #[must_use]
    pub fn is_this_machine(&self, known: &KnownHost) -> bool {
        matches!(
            HostKey::existing_public(&self.paths.state_dir),
            Ok(Some(own)) if own.to_string() == known.host_key
        )
    }

    /// Open a client for saved host `alias`, whose record the caller has
    /// already read as `known`. A saved host that is this machine is reached
    /// over its local socket: it is not paired with itself.
    ///
    /// Every read of the known-hosts store syncs it (and its directory) to
    /// disk, and recording the route takes the store's exclusive lock. A
    /// caller that opens a client per request (`invoke-service`, which carries
    /// every consensus RPC) reads the record once and passes it here; the
    /// route is written only when it changed, so a steady link costs no lock
    /// and no sync. Under I/O pressure those syncs serialized behind the lock
    /// took whole seconds out of a request's budget.
    pub async fn open_known(
        &self,
        alias: &str,
        known: KnownHost,
        client_name: &str,
    ) -> Result<BmuxClient> {
        if self.is_this_machine(&known) {
            return BmuxClient::connect_with_paths(&self.paths, client_name)
                .await
                .map_err(|error| bmux_error::Error::new(error).context(alias.to_owned()));
        }
        let host_key: bmux_plugin_sdk::rt::quic::PublicKey = known
            .host_key
            .parse()
            .map_err(|_| bmux_error::err!("saved host '{alias}' has an invalid host key"))?;
        let device = DeviceKey::load_or_create(&self.paths.state_dir, CLIENT_PROFILE)?;
        let manager = ConnectionManager::shared(device.secret(), &client_transport(&self.paths)?);
        let route = HostRoute {
            host_key,
            addrs: known.addrs.clone(),
            relay: known.relay.clone(),
        };
        let compression = load_config(&self.paths)?.behavior.compression.policy();
        let (stream, path) = open_stream(&manager, &route, CONNECT_TIMEOUT)
            .await
            .map_err(|error| explain(alias, error))?;
        let client = match BmuxClient::connect_with_bridge_stream(
            stream,
            HELLO_TIMEOUT,
            client_name.to_owned(),
            known.principal,
            ConnectionLocality::Remote(compression),
        )
        .await
        {
            Ok(client) => client,
            Err(error) => {
                // The host closes refused connections right after the handshake.
                if let Ok(connection) = manager.connection(&route, CONNECT_TIMEOUT).await {
                    let _ = bmux_plugin_sdk::rt::time::timeout(
                        Duration::from_secs(1),
                        connection.closed(),
                    )
                    .await;
                    if let Some(refused) = refused(&connection) {
                        return Err(bmux_error::Error::new(refused).context(alias.to_owned()));
                    }
                }
                return Err(
                    bmux_error::Error::new(error).context(format!("{alias}: handshake failed"))
                );
            }
        };
        if known.last_path.as_deref() != Some(path)
            && let Ok(hosts) = KnownHosts::open(&self.paths.state_dir, CLIENT_PROFILE)
        {
            let _ = hosts.record_connection(alias, &known.host_key, path);
        }
        Ok(client)
    }
}

/// One new bmux stream to `route`, plus the path in use.
pub async fn open_stream(
    manager: &ConnectionManager,
    route: &HostRoute,
    timeout: Duration,
) -> Result<(bmux_ipc::transport::ErasedIpcStream, &'static str)> {
    let (stream, path) = manager.open_stream(route, timeout).await?;
    Ok((
        bmux_ipc::transport::ErasedIpcStream::new(Box::new(stream)),
        path,
    ))
}

/// Turn a dial failure into a distinct, actionable message.
#[must_use]
pub fn explain(alias: &str, error: bmux_error::Error) -> bmux_error::Error {
    let text = format!("{error:#}");
    if text.contains("invalid peer certificate") {
        return host_key_changed(alias);
    }
    if text.contains("did not answer") {
        return bmux_error::err!(
            "{alias}: the host did not answer. Check that it is online and has remote access enabled (`bmux remote status` on the host)"
        );
    }
    error.context(format!("{alias}: could not connect"))
}

/// The connections plugin settings of the configuration at `paths`.
pub fn remote_settings(paths: &bmux_config::ConfigPaths) -> Result<RemoteSettings> {
    RemoteSettings::load(load_config(paths)?.plugins.settings.get("bmux.connections"))
}

fn load_config(paths: &bmux_config::ConfigPaths) -> Result<bmux_config::BmuxConfig> {
    Ok(
        bmux_config::BmuxConfig::load_isolated_with_paths_and_overrides(
            paths,
            &bmux_config::ConfigLoadOverrides::default(),
        )?,
    )
}

/// This client's endpoint settings (`remote.relay`, `remote.bind_addr`),
/// from the connections plugin settings.
pub fn client_transport(paths: &bmux_config::ConfigPaths) -> Result<ClientTransport> {
    let settings = remote_settings(paths)?;
    Ok(ClientTransport {
        relay: settings.relay,
        bind_addr: settings.bind_addr,
        links: settings.links,
        link_tuning: settings.link_tuning,
    })
}

impl TransportConnector for SavedHostConnector {
    fn supports(&self, target: &str) -> bool {
        bmux_remote_transport::storage::valid_component(target)
            && matches!(self.saved(target), Ok(Some(_)))
    }

    fn connect<'a>(
        &'a self,
        target: &'a str,
        client_name: &'static str,
    ) -> TransportConnectFuture<'a> {
        Box::pin(async move {
            self.open(target, client_name).await.map_err(|error| {
                // Retrying cannot succeed, so callers such as a resuming
                // attach stop instead of dialing again.
                let kind = if refuses_device(&error) {
                    std::io::ErrorKind::PermissionDenied
                } else {
                    std::io::ErrorKind::Other
                };
                ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(
                    std::io::Error::new(kind, format!("{error:#}")),
                ))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_fs::standard::temp_dir::tempdir;

    #[test]
    fn a_broken_record_of_whose_pairings_to_use_is_no_missing_host() {
        let root = tempdir().expect("a directory");
        let at = |name: &str| root.path().join(name);
        let paths =
            bmux_config::ConfigPaths::new(at("config"), at("runtime"), at("data"), at("state"));
        let connector = SavedHostConnector::new(paths);
        assert!(connector.saved("desk").expect("told").is_none());
        assert!(!at("state").exists(), "asking made something");
        bmux_remote_transport::storage::connections_dir(&at("state")).expect("a directory");
        std::fs::write(at("state/connections/pairings.json"), "{").expect("written");
        assert!(connector.saved("desk").is_err());
    }
}
