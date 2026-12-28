//! Hosting on this machine: the host key, the persisted enable preference, the
//! trust store and listener while hosting, and pairing sessions.
use crate::audit::{Event as AuditEvent, Kind as AuditKind};
use crate::config::{RelayPolicy, RemoteSettings};
use crate::identity::{HostKey, HostLock};
use crate::link::PairingLink;
use crate::machine_name::machine_name;
use crate::pairing::protocol::Refusal;
use crate::pairing::{Decision, Event, Sessions};
use crate::roles::RoleGrants;
use crate::storage::{self, RecordStore};
use crate::transport::listener::{Listener, ListenerContext, LiveSummary};
use crate::trust::{Device, DeviceState, RevokedBy, Role, TrustStore};
use bmux_error::{Context, Result, ensure};
use bmux_plugin::stream_admission::IngressPort;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::{Arc, Mutex};

/// How long stopping waits for the last writes to the trust store. They are
/// short commits, but each waits for the disk. Well below the 25 seconds a
/// `bmux remote` command waits for its answer (`cli::host::connect`), which
/// also covers the rest of a reset, and the 30 a plugin's teardown may take.
const TRUST_CLOSE: Duration = Duration::from_secs(10);

struct Hosting {
    lock: HostLock,
    trust: Arc<TrustStore>,
    listener: Listener,
}

/// Non-secret hosting status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub enabled: bool,
    pub source: &'static str,
    pub endpoint_id: String,
    pub bound_addrs: Vec<String>,
    pub relay_mode: &'static str,
    pub relay: Option<String>,
    pub relay_connected: bool,
    pub relay_latency: Option<Duration>,
    pub warning: Option<String>,
}

/// Holds the secret-bearing link: no `Debug`.
#[derive(Clone)]
pub struct OpenedPairing {
    pub session_id: String,
    pub link: String,
    pub expires_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    version: u32,
    enabled: Option<bool>,
}

fn preference_store(state_dir: &Path) -> Result<RecordStore> {
    let root = storage::connections_dir(state_dir)?;
    RecordStore::new(storage::PrivateDirectory::open(&root)?, "hosting.json")
}

/// The persisted `remote enable` / `remote disable` choice, if any.
pub fn preference(state_dir: &Path) -> Result<Option<bool>> {
    let Some(bytes) = preference_store(state_dir)?.read()? else {
        return Ok(None);
    };
    let preference: Preference = serde_json::from_slice(&bytes)
        .map_err(|_| bmux_error::err!("invalid hosting preference"))?;
    Ok(preference.enabled)
}

fn set_preference(state_dir: &Path, enabled: bool) -> Result<()> {
    preference_store(state_dir)?.transaction(|bytes| {
        *bytes = Some(serde_json::to_vec(&Preference {
            version: 1,
            enabled: Some(enabled),
        })?);
        Ok(())
    })
}

/// Run `future` on the host runtime (plug-rt) and wait for its output.
///
/// Only for the plugin's synchronous host entries (activation and service
/// bodies), which the host runs on its blocking callback workers so their
/// host calls stay inside the callback entry. Never call it from async code:
/// a runtime worker must not block.
pub fn wait<F, T>(future: F) -> Result<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
    // Detached: the result comes back on the channel. A task that cannot be
    // spawned drops `future` and the sender with it.
    drop(bmux_plugin_sdk::rt::spawn_named(
        "connections-host-entry",
        async move {
            let _ = sender.send(future.await);
        },
    ));
    receiver
        .recv()
        .map_err(|_| bmux_error::err!("the host runtime did not run remote access work"))
}

pub struct Host {
    state_dir: PathBuf,
    settings: RemoteSettings,
    key: Mutex<HostKey>,
    sessions: Arc<Sessions>,
    /// Held while hosting starts or stops, or the trust store is used, one at
    /// a time. That work waits for the host runtime ([`wait`]), so only the
    /// blocking callback workers take this lock: a runtime worker waiting for
    /// it could be the one that work waits for.
    changing: Mutex<()>,
    /// Runtime workers take this lock too, so it is never held across a wait.
    hosting: Mutex<Option<Hosting>>,
    /// Set by [`Host::shutdown`]: hosting that was starting then does not.
    ended: AtomicBool,
    warning: Mutex<Option<String>>,
    ingress: Mutex<Option<IngressPort>>,
    forward: Mutex<Option<Arc<dyn bmux_remote_transport::transport::forward::Resolver>>>,
}

impl Host {
    pub fn new(state_dir: &Path, settings: RemoteSettings) -> Result<Self> {
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            key: Mutex::new(HostKey::load_or_create(state_dir)?),
            settings,
            sessions: Arc::default(),
            changing: Mutex::new(()),
            hosting: Mutex::new(None),
            ended: AtomicBool::new(false),
            warning: Mutex::new(None),
            ingress: Mutex::new(None),
            forward: Mutex::new(None),
        })
    }

    fn key(&self) -> HostKey {
        lock(&self.key).clone()
    }

    pub fn set_ingress(&self, ingress: Option<IngressPort>) {
        *lock(&self.ingress) = ingress;
    }

    /// What forward targets mean on this host. Applies from the next start:
    /// hosting offers `bmux/forward/1` only with a resolver.
    pub fn set_forward(
        &self,
        resolver: Option<Arc<dyn bmux_remote_transport::transport::forward::Resolver>>,
    ) {
        *lock(&self.forward) = resolver;
    }

    fn source(&self, preference: Option<bool>) -> &'static str {
        source(&self.settings, preference)
    }

    pub fn status(&self) -> Status {
        let hosting = lock(&self.hosting);
        let (bound_addrs, relay) = hosting.as_ref().map_or_else(
            || (Vec::new(), RelayState::default()),
            |hosting| {
                let endpoint = hosting.listener.endpoint();
                let mut bound: Vec<_> = endpoint
                    .bound_sockets()
                    .into_iter()
                    .map(|addr| addr.to_string())
                    .collect();
                bound.sort();
                (bound, homed_relay_state(&hosting.listener.endpoints()))
            },
        );
        Status {
            enabled: hosting.is_some(),
            source: self.source(preference(&self.state_dir).ok().flatten()),
            endpoint_id: self.key().public().to_string(),
            bound_addrs,
            relay_mode: crate::relay::name(&self.settings.relay),
            relay: relay.url,
            relay_connected: relay.connected,
            relay_latency: relay.latency,
            warning: lock(&self.warning).clone(),
        }
    }

    /// Whether hosting serves links (on unless `remote.links = false`).
    const fn links(&self) -> bool {
        self.settings.links
    }

    /// The endpoints to host on, by home name, the primary first. Without
    /// `links`, one endpoint under the relay policy's own mode, as before
    /// links. With them, one per home of the policy (n0's and bmux's under
    /// `auto`): the primary alone advertises the external addresses and
    /// publishes address lookups, so the others never replace its record;
    /// they bind the primary's IP with any port.
    fn endpoint_configs(
        &self,
        links: bool,
    ) -> Vec<(&'static str, bmux_plugin_sdk::rt::quic::EndpointConfig)> {
        let primary = crate::transport::config(
            self.key().secret(),
            &self.settings.relay,
            self.settings.bind_addr,
            &self.settings.external_addrs,
        );
        if !links {
            return vec![("primary", primary)];
        }
        let homes = crate::relay::relays(&self.settings.relay).relay_homes();
        homes
            .into_iter()
            .enumerate()
            .map(|(index, home)| {
                let config = if index == 0 {
                    bmux_plugin_sdk::rt::quic::EndpointConfig {
                        relay: crate::relay::mode(&home),
                        ..primary.clone()
                    }
                } else {
                    bmux_plugin_sdk::rt::quic::EndpointConfig {
                        relay: crate::relay::mode(&home),
                        bind_addr: self
                            .settings
                            .bind_addr
                            .map(|addr| SocketAddr::new(addr.ip(), 0)),
                        external_addrs: Vec::new(),
                        ..bmux_plugin_sdk::rt::quic::EndpointConfig::new(
                            self.key().secret().clone(),
                        )
                    }
                };
                (crate::relay::home_name(&home), config)
            })
            .collect()
    }

    /// `switchy_connect`'s report of the host's links, as JSON; `None` when
    /// not hosting or links are not served.
    pub fn links_report(&self) -> Option<serde_json::Value> {
        lock(&self.hosting)
            .as_ref()
            .and_then(|hosting| hosting.listener.links_report())
    }

    /// What the hosting endpoint did lately (relays, incoming connections)
    /// and its transport's details; empty when not hosting.
    pub fn observation(&self) -> bmux_plugin_sdk::rt::quic::Observation {
        lock(&self.hosting)
            .as_ref()
            .map_or_default(|hosting| hosting.listener.endpoint().observation())
    }

    /// Start hosting (idempotent). Fails when configuration prohibits it,
    /// another runtime hosts, or the server offers no stream ingress.
    pub fn start(&self, grants: &dyn RoleGrants) -> Result<()> {
        ensure!(
            self.settings.allow_full_runtime_ingress != Some(false),
            "remote hosting is prohibited by allow_full_runtime_ingress = false in the connections plugin settings"
        );
        let _changing = lock(&self.changing);
        if lock(&self.hosting).is_some() {
            return Ok(());
        }
        let ingress = lock(&self.ingress)
            .clone()
            .context("this server does not accept remote streams")?;
        let host_lock = HostLock::acquire(&self.state_dir)?;
        let trust = Arc::new(TrustStore::open(&storage::connections_dir(
            &self.state_dir,
        )?)?);
        if let Err(error) = trust.recover(|principal| grants.get(principal)) {
            switchy_log::warn!("device recovery deferred: {error:#}");
        }
        // Links hand their session streams to the server through the host
        // runtime; a host that cannot take them (one from before pipes,
        // under a dynamic plugin) gets no links, so clients dial the plain
        // ALPNs instead of links whose every stream would fail.
        let links = self.links() && wait(bmux_plugin_sdk::rt::io::hand_off_available())?;
        if self.links() && !links {
            switchy_log::warn!(
                "connections.links.unavailable: the host runtime predates stream hand-off pipes; serving plain connections only"
            );
        }
        let configs = self.endpoint_configs(links);
        let context = ListenerContext {
            trust: Arc::clone(&trust),
            sessions: Arc::clone(&self.sessions),
            ingress,
            host_key: self.key().public(),
            host_secret: self.key().secret().clone(),
            refusals: Arc::default(),
            forward: lock(&self.forward).clone(),
            link_tuning: self.settings.link_tuning,
        };
        let listener = wait(Listener::start(configs, context, links))??;
        let started = Hosting {
            lock: host_lock,
            trust,
            listener,
        };
        let late = {
            let mut hosting = lock(&self.hosting);
            if self.ended.load(Ordering::SeqCst) {
                Some(started)
            } else {
                *hosting = Some(started);
                None
            }
        };
        if let Some(late) = late {
            wait(Self::close(late))?;
            bmux_error::bail!("remote access is shutting down");
        }
        *lock(&self.warning) = None;
        Ok(())
    }

    /// Stop hosting from a synchronous host entry: every remote connection
    /// closes.
    pub fn stop(&self) -> Result<()> {
        let _changing = lock(&self.changing);
        let hosting = lock(&self.hosting).take();
        if let Some(hosting) = hosting {
            wait(Self::close(hosting))?;
        }
        Ok(())
    }

    /// Stop hosting from async code (deactivation), for good: every remote
    /// connection closes.
    pub async fn shutdown(&self) {
        let hosting = {
            let mut hosting = lock(&self.hosting);
            self.ended.store(true, Ordering::SeqCst);
            hosting.take()
        };
        if let Some(hosting) = hosting {
            Self::close(hosting).await;
        }
    }

    /// Stop, and return once the trust store can be opened again: ended
    /// connections still write to it (their audit events, for one) on their
    /// own tasks after the listener stopped. The host lock is held until then.
    async fn close(hosting: Hosting) {
        let Hosting {
            lock,
            trust,
            mut listener,
        } = hosting;
        listener.stop().await;
        let closed = trust.closed();
        drop((listener, trust));
        if bmux_plugin_sdk::rt::time::timeout(TRUST_CLOSE, closed)
            .await
            .is_err()
        {
            switchy_log::warn!(
                "connections.trust_store.still_open: hosting stopped, but its trust store is still in use"
            );
        }
        drop(lock);
    }

    /// Start at activation when configuration and the persisted choice allow.
    /// A bind failure is a warning: local terminals keep working.
    pub fn start_at_activation(&self, grants: &dyn RoleGrants) -> Result<()> {
        let preference = preference(&self.state_dir)?;
        if !self.settings.startup_enabled(preference) {
            return Ok(());
        }
        if let Err(error) = self.start(grants) {
            self.warn_unavailable(&error);
        }
        Ok(())
    }

    /// Keep `error`, for which hosting that should be on did not start, as the
    /// status's warning.
    fn warn_unavailable(&self, error: &bmux_error::Error) {
        let warning = format!(
            "Remote access unavailable: {}. Local terminals remain available. Use `bmux remote enable --yes` to retry.",
            if error
                .chain()
                .any(<dyn std::error::Error>::is::<crate::transport::listener::BindFailure>)
            {
                "could not bind the configured remote endpoint".to_owned()
            } else {
                format!("{error:#}")
            }
        );
        switchy_log::warn!("{warning}");
        *lock(&self.warning) = Some(warning);
    }

    pub fn set_enabled(&self, enabled: bool, grants: &dyn RoleGrants) -> Result<Status> {
        if enabled {
            ensure!(
                self.settings.allow_full_runtime_ingress != Some(false),
                "remote hosting is prohibited by allow_full_runtime_ingress = false; change the connections plugin settings and restart first"
            );
            self.start(grants)?;
            set_preference(&self.state_dir, true)?;
        } else {
            set_preference(&self.state_dir, false)?;
            self.stop()?;
        }
        Ok(self.status())
    }

    /// Make this machine a new host: every paired device is revoked and the
    /// host key replaced, then hosting continues. For a machine whose disk was
    /// copied, which would otherwise share both with the original.
    ///
    /// Hosting that should be on but is not running (an earlier reset could not
    /// start it again) starts too; hosting turned off stays off. A failure says
    /// what was done and which command finishes the job.
    pub fn reset(&self, grants: &dyn RoleGrants) -> Result<()> {
        let wanted = lock(&self.hosting).is_some()
            || self.settings.startup_enabled(preference(&self.state_dir)?);
        self.revoke_all(grants).context(
            "the reset is unfinished: some paired devices may still have access and this machine keeps its host key; run `bmux remote reset --yes` again",
        )?;
        self.replace_key().context(
            "the reset is unfinished: every paired device is revoked, but this machine keeps its host key and remote access may be off; run `bmux remote reset --yes` again",
        )?;
        if wanted && let Err(error) = self.start(grants) {
            self.warn_unavailable(&error);
            return Err(error.context(
                "this machine has a new host key and every paired device is revoked, but remote access is off because it did not start again; run `bmux remote enable --yes` to turn it on",
            ));
        }
        Ok(())
    }

    fn revoke_all(&self, grants: &dyn RoleGrants) -> Result<()> {
        for device in self.list_devices(grants)? {
            if device.state != DeviceState::Revoked {
                self.revoke(&device.key, grants)?;
            }
        }
        Ok(())
    }

    /// Stop hosting and give this machine another host key.
    fn replace_key(&self) -> Result<()> {
        self.stop()?;
        let key = HostKey::replace(&self.state_dir, &HostLock::acquire(&self.state_dir)?)?;
        *lock(&self.key) = key;
        Ok(())
    }

    /// Run `f` on the trust store: the hosting one, or one opened briefly.
    /// Only on the blocking callback workers (see `changing`).
    fn with_trust<T>(
        &self,
        grants: &dyn RoleGrants,
        f: impl FnOnce(&TrustStore) -> Result<T>,
    ) -> Result<T> {
        let _changing = lock(&self.changing);
        let hosting = lock(&self.hosting)
            .as_ref()
            .map(|hosting| Arc::clone(&hosting.trust));
        if let Some(trust) = hosting {
            return f(&trust);
        }
        let _lock = HostLock::acquire(&self.state_dir)?;
        let trust = TrustStore::open(&storage::connections_dir(&self.state_dir)?)?;
        trust.recover(|principal| grants.get(principal))?;
        f(&trust)
    }

    pub fn list_devices(&self, grants: &dyn RoleGrants) -> Result<Vec<Device>> {
        self.with_trust(grants, |trust| Ok(trust.list()))
    }

    /// The newest `limit` audit events, oldest first.
    pub fn audit_log(&self, limit: usize, grants: &dyn RoleGrants) -> Result<Vec<AuditEvent>> {
        self.with_trust(grants, |trust| trust.audit(limit))
    }

    pub fn live_connections(&self) -> Vec<LiveSummary> {
        lock(&self.hosting)
            .as_ref()
            .map_or_else(Vec::new, |hosting| hosting.listener.live().summaries())
    }

    /// Revoke: the device's connections close now and reconnects are refused.
    /// The owner's revocation sticks: cluster membership never re-admits the
    /// device (see [`Self::admit_peer`]); only pairing it again does.
    ///
    /// Fails, after revoking, when the device's role grant could not be
    /// cleared: running it again finishes the job.
    pub fn revoke(&self, selector: &str, grants: &dyn RoleGrants) -> Result<Device> {
        self.with_trust(grants, |trust| {
            let device = trust.find(selector)?;
            let revoked = trust.revoke(&device.key, RevokedBy::Owner)?;
            trust.record(&AuditEvent::new(AuditKind::Revoked).device(&revoked));
            grants.clear(device.principal).with_context(|| {
                format!(
                    "{} is revoked and its connections closed, but its role grant could not be cleared; run the revoke again",
                    revoked.name
                )
            })?;
            Ok(revoked)
        })
    }

    /// Admit a peer another local authority vouches for: the device becomes
    /// active with the full role and the principal derived from its key.
    /// Returns the device and whether it was newly admitted (an already active
    /// device is left as it is). A device the owner revoked is left revoked
    /// and returned as it is (not created): the owner's revocation outlasts
    /// the authority's vouching until the device is paired again.
    pub fn admit_peer(
        &self,
        device_key: &str,
        name: &str,
        grants: &dyn RoleGrants,
    ) -> Result<(Device, bool)> {
        let key = crate::peer_trust::canonical_key(device_key).context("invalid device key")?;
        ensure!(
            key != self.key().public().to_string(),
            "a host never admits its own host key as a device"
        );
        crate::known_hosts::valid_alias(name).context("invalid device name")?;
        self.with_trust(grants, |trust| {
            if let Some(device) = trust.get(&key)
                && (device.state == DeviceState::Active || owner_revoked(&device))
            {
                return Ok((device, false));
            }
            let taken = |candidate: &str| {
                trust.list().iter().any(|device| {
                    device.name == candidate
                        && device.key != key
                        && device.state != DeviceState::Revoked
                })
            };
            let name = std::iter::once(name.to_owned())
                .chain((2..1_000).map(|n| format!("{name}-{n}")))
                .find(|candidate| !taken(candidate))
                .context("no free device name")?;
            let pending = trust.stage_pending_as(
                &key,
                &name,
                Role::Full,
                crate::peer_trust::peer_principal(&key),
            )?;
            if let Err(error) = grants.grant_peer(pending.principal) {
                trust.discard_pending(&key)?;
                return Err(error.context("granting the role failed; the peer was not admitted"));
            }
            let device = trust.activate(&key)?;
            trust.record(
                &AuditEvent::new(AuditKind::Paired)
                    .device(&device)
                    .detail("admitted as a peer"),
            );
            Ok((device, true))
        })
    }

    /// Revoke the active device with exactly this key. False when it was not
    /// active.
    pub fn revoke_key(&self, device_key: &str, grants: &dyn RoleGrants) -> Result<bool> {
        let key = crate::peer_trust::canonical_key(device_key).context("invalid device key")?;
        self.with_trust(grants, |trust| {
            let Some(device) = trust.get(&key) else {
                return Ok(false);
            };
            if device.state != DeviceState::Active {
                return Ok(false);
            }
            let revoked = trust.revoke(&key, RevokedBy::Cluster)?;
            if let Err(error) = grants.clear_peer(device.principal) {
                switchy_log::warn!("revoked peer keeps a stale role grant: {error:#}");
            }
            trust.record(&AuditEvent::new(AuditKind::Revoked).device(&revoked));
            Ok(true)
        })
    }

    /// How other machines reach and recognize this one.
    pub fn transport_identity(&self) -> Result<crate::peer_trust::TransportIdentity> {
        let device = crate::identity::DeviceKey::load_or_create(
            &self.state_dir,
            crate::cli::CLIENT_PROFILE,
        )?;
        let (addrs, relay) = lock(&self.hosting).as_ref().map_or_else(
            || (self.settings.external_addrs.clone(), None),
            |hosting| self.address_hints(&hosting.listener.endpoints()),
        );
        Ok(crate::peer_trust::TransportIdentity {
            host_key: self.key().public().to_string(),
            device_key: device.public().to_string(),
            addrs,
            relay,
            host_name: crate::peer_trust::alias_from_host_name(&machine_name()),
        })
    }

    /// Address hints for this host: configured external addresses first,
    /// then what the primary endpoint knows, and a relay: the first
    /// endpoint's (in home order) that has one, so a host whose primary
    /// home is unreachable still names the relay its next home is on.
    fn address_hints(
        &self,
        endpoints: &[bmux_plugin_sdk::rt::quic::Endpoint],
    ) -> (Vec<SocketAddr>, Option<String>) {
        let Some(endpoint) = endpoints.first() else {
            return (self.settings.external_addrs.clone(), None);
        };
        let addr = endpoint.addr();
        let mut addrs = self.settings.external_addrs.clone();
        let mut known: Vec<_> = addr.ip_addrs().copied().collect();
        if known.is_empty() {
            known = endpoint
                .bound_sockets()
                .into_iter()
                .filter(|addr| !addr.ip().is_unspecified())
                .collect();
        }
        for addr in known {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        let relay = endpoints
            .iter()
            .find_map(|endpoint| endpoint.addr().relay_urls().next().map(ToString::to_string))
            // Not connected to a relay yet: hint a configured one.
            .or_else(|| self.configured_relay());
        (addrs, relay)
    }

    /// The relay to hint before any endpoint is on one: the policy's own
    /// fixed relays, or with links the first relay a home names (bmux's,
    /// under `auto`, whose standby endpoint is homed there).
    fn configured_relay(&self) -> Option<String> {
        if self.links() {
            crate::relay::relays(&self.settings.relay)
                .relay_homes()
                .into_iter()
                .find_map(|home| home.urls().first().cloned())
        } else {
            crate::relay::fixed_relays(&self.settings.relay)
                .into_iter()
                .next()
        }
    }

    pub fn set_role(&self, selector: &str, role: Role, grants: &dyn RoleGrants) -> Result<Device> {
        self.with_trust(grants, |trust| {
            let device = trust.find(selector)?;
            ensure!(
                device.state == DeviceState::Active,
                "device '{}' is not active",
                device.name
            );
            grants.set(device.principal, role)?;
            let changed = trust.set_role(&device.key, role)?;
            trust.record(
                &AuditEvent::new(AuditKind::RoleChanged)
                    .device(&changed)
                    .detail(format!("was {}", role_name(device.role))),
            );
            Ok(changed)
        })
    }

    pub fn begin_pairing(
        &self,
        role: Role,
        name: Option<String>,
        ttl: Duration,
    ) -> Result<OpenedPairing> {
        if let Some(name) = &name {
            crate::known_hosts::valid_alias(name).context("invalid device name")?;
        }
        let endpoints = lock(&self.hosting)
            .as_ref()
            .map(|hosting| hosting.listener.endpoints())
            .context("remote hosting is off; run `bmux remote enable` first")?;
        if !matches!(self.settings.relay, RelayPolicy::Disabled) {
            // Give the relay a moment so the link carries a relay hint.
            let waiting = endpoints[0].clone();
            wait(async move {
                let _ =
                    bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(3), waiting.online())
                        .await;
            })?;
        }
        let ttl = if ttl.is_zero() {
            crate::pairing::DEFAULT_TTL
        } else {
            ttl
        };
        let opened = self.sessions.open(role, name, ttl)?;
        let (addrs, relay) = self.address_hints(&endpoints);
        let link = PairingLink {
            host_key: self.key().public(),
            secret: opened.secret,
            relay,
            addrs,
        }
        .encode()?;
        self.sync_pairing();
        Ok(OpenedPairing {
            session_id: opened.session_id,
            link,
            expires_at: opened.expires_at_unix,
        })
    }

    /// Accept pairing connections exactly while a session is open. A session that
    /// ends because a newer one replaced it must not close pairing for the newer one.
    fn sync_pairing(&self) {
        if let Some(hosting) = lock(&self.hosting).as_ref() {
            // Read under the lock, so that the last to set it saw the latest.
            hosting.listener.set_pairing(self.sessions.is_open());
        }
    }

    pub async fn next_pairing_event(&self, session_id: &str, timeout: Duration) -> Result<Event> {
        let event = self.sessions.next_event(session_id, timeout).await?;
        if matches!(event, Event::Ended { .. }) {
            self.sync_pairing();
        }
        Ok(event)
    }

    /// Approve or reject a waiting request. Approval is the recoverable
    /// transition: device pending -> role granted -> device active.
    pub fn decide_pairing(
        &self,
        session_id: &str,
        request_id: &str,
        approve: bool,
        grants: &dyn RoleGrants,
    ) -> Result<Option<Device>> {
        let approval = self.sessions.take(session_id, request_id)?;
        if !approve {
            let mut event = AuditEvent::new(AuditKind::PairRejected)
                .key(&approval.device_key.to_string())
                .detail("rejected by the owner");
            event.device_name = Some(approval.name.clone());
            event.role = Some(approval.role);
            approval.resolve(Decision::Refused(Refusal::Rejected));
            let _ = self.with_trust(grants, |trust| {
                trust.record(&event);
                Ok(())
            });
            return Ok(None);
        }
        self.approve(session_id, approval, grants, |trust, key, approval| {
            let pending = trust.stage_pending(key, &approval.name, approval.role)?;
            Ok(grants.set(pending.principal, approval.role))
        })
        .map(Some)
    }

    /// Approve a waiting request as a peer ([`Self::admit_peer`]): with the full role, and the
    /// principal both sides derive from its key.
    pub fn approve_peer(
        &self,
        session_id: &str,
        request_id: &str,
        grants: &dyn RoleGrants,
    ) -> Result<Device> {
        let approval = self.sessions.take(session_id, request_id)?;
        self.approve(session_id, approval, grants, |trust, key, approval| {
            let principal = crate::peer_trust::peer_principal(key);
            trust.stage_pending_as(key, &approval.name, Role::Full, principal)?;
            Ok(grants.grant_peer(principal))
        })
    }

    /// Pair the device of `approval`. `stage` stages it as pending, and answers whether its
    /// role was granted.
    fn approve(
        &self,
        session_id: &str,
        approval: crate::pairing::Approval,
        grants: &dyn RoleGrants,
        stage: impl FnOnce(&TrustStore, &str, &crate::pairing::Approval) -> Result<Result<()>>,
    ) -> Result<Device> {
        let key = approval.device_key.to_string();
        let result = self.with_trust(grants, |trust| {
            if let Err(error) = stage(trust, &key, &approval)? {
                trust.discard_pending(&key)?;
                return Err(error.context("granting the role failed; the device was not paired"));
            }
            let device = trust.activate(&key)?;
            trust.record(&AuditEvent::new(AuditKind::Paired).device(&device));
            Ok(device)
        });
        match result {
            Ok(device) => {
                approval.resolve(Decision::Approved {
                    principal: device.principal,
                    host_name: machine_name(),
                    role: device.role,
                });
                // The secret is single-use.
                self.sessions.end(session_id, Refusal::Expired);
                self.sync_pairing();
                Ok(device)
            }
            Err(error) => {
                approval.resolve(Decision::Refused(Refusal::Failed));
                Err(error)
            }
        }
    }

    pub fn end_pairing(&self, session_id: &str) {
        self.sessions.close(session_id);
        self.sync_pairing();
    }
}

/// Whether the owner revoked `device` by hand, so no other authority may
/// re-admit it. A revoked record from before `revoked_by` was kept counts as
/// the owner's unless its principal is the one peers are admitted as: a peer
/// admitted by cluster membership and revoked when its member left (re-admitted
/// when it rejoins, as before).
pub fn owner_revoked(device: &Device) -> bool {
    device.state == DeviceState::Revoked
        && device.revoked_by.map_or_else(
            || device.principal != crate::peer_trust::peer_principal(&device.key),
            |by| by == RevokedBy::Owner,
        )
}

/// Where the hosting choice comes from, in the order the policy applies.
pub fn source(settings: &RemoteSettings, preference: Option<bool>) -> &'static str {
    if settings.allow_full_runtime_ingress == Some(false) {
        return "config: prohibited";
    }
    match preference {
        Some(true) => "remote enable",
        Some(false) => "remote disable",
        None if settings.startup_enabled(None) => "config: auto_start",
        None if settings.allow_full_runtime_ingress == Some(true) => "config: allowed",
        None => "default",
    }
}

/// A sentence for `source`: why hosting is on or off.
pub fn explain_source(enabled: bool, source: &str) -> &'static str {
    match (enabled, source) {
        (_, "config: prohibited") => {
            "prohibited by allow_full_runtime_ingress = false in the connections plugin settings"
        }
        (true, "remote enable") => "turned on with `bmux remote enable`",
        (false, "remote enable") => {
            "turned on with `bmux remote enable`, but not running here (see the warning, or start bmux)"
        }
        (_, "remote disable") => "turned off with `bmux remote disable`",
        (true, "config: auto_start") => "started by remote.auto_start in the configuration",
        (false, "config: auto_start") => {
            "remote.auto_start is set, but hosting is not running here (see the warning, or start bmux)"
        }
        (_, "config: allowed") => "allowed by configuration; turn it on with `bmux remote enable`",
        _ => "off by default; turn it on with `bmux remote enable`",
    }
}

pub const fn role_name(role: Role) -> &'static str {
    match role {
        Role::Full => "full",
        Role::ViewOnly => "view-only",
    }
}

/// The home relay, whether the endpoint reaches it, and its latency.
#[derive(Clone, Debug, Default)]
pub struct RelayState {
    pub url: Option<String>,
    pub connected: bool,
    pub latency: Option<Duration>,
}

/// The relay state of `endpoint`, from its home relay status and its latest
/// network report.
pub fn relay_state(endpoint: &bmux_plugin_sdk::rt::quic::Endpoint) -> RelayState {
    let info = endpoint.relay_info();
    let connected = info.home.iter().find(|(_, connected)| *connected);
    let url = connected
        .or_else(|| info.home.first())
        .map(|(url, _)| url.clone())
        .or_else(|| info.addr_relays.first().cloned());
    let latency = url.as_ref().or(info.preferred.as_ref()).and_then(|wanted| {
        info.latencies
            .iter()
            .filter(|(relay, _)| relay == wanted)
            .map(|(_, latency)| *latency)
            .min()
    });
    RelayState {
        url,
        connected: connected.is_some(),
        latency,
    }
}

/// The relay state of the first of `endpoints` (in home order) connected
/// to a relay, else of the primary: a host whose primary home is
/// unreachable shows the relay its next home is on.
fn homed_relay_state(endpoints: &[bmux_plugin_sdk::rt::quic::Endpoint]) -> RelayState {
    let mut states = endpoints.iter().map(relay_state);
    let Some(primary) = states.next() else {
        return RelayState::default();
    };
    if primary.connected {
        return primary;
    }
    states.find(|state| state.connected).unwrap_or(primary)
}

/// What this machine has stored about hosting, read without a server and
/// without creating anything: `None` fields were never written.
pub struct Stored {
    pub host_key: Option<bmux_plugin_sdk::rt::quic::PublicKey>,
    pub preference: Option<bool>,
}

/// Read the stored host key and hosting choice; creates nothing.
pub fn stored(state_dir: &Path) -> Result<Stored> {
    let directory = state_dir.join("connections");
    if !storage::exists(&directory) {
        return Ok(Stored {
            host_key: None,
            preference: None,
        });
    }
    let host_key = if storage::exists(&directory.join("host.key")) {
        Some(HostKey::load_or_create(state_dir)?.public())
    } else {
        None
    };
    let preference = if storage::exists(&directory.join("hosting.json")) {
        preference(state_dir)?
    } else {
        None
    };
    Ok(Stored {
        host_key,
        preference,
    })
}

/// Run `f` on this machine's trust store while no server hosts, under the
/// host lock. `None` when this machine never hosted (nothing is created).
pub fn offline_trust<T>(
    state_dir: &Path,
    f: impl FnOnce(&TrustStore) -> Result<T>,
) -> Result<Option<T>> {
    if !storage::exists(&state_dir.join("connections").join("trust.redb")) {
        return Ok(None);
    }
    let _lock = HostLock::acquire(state_dir)?;
    let trust = TrustStore::open(&storage::connections_dir(state_dir)?)?;
    f(&trust).map(Some)
}

fn lock<T>(mutex: &Mutex<T>) -> switchy_thread::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
}

// Over real sockets, on Tokio, which simulated streams do not work with.
#[cfg(all(test, not(feature = "simulator")))]
#[path = "host_tests.rs"]
mod tests;
