//! Generated providers call Host directly. Participant IDs are bound to the
//! authenticated BMUX connection, never accepted as bearer credentials.
use crate::declaration::provides::{presenter_host_v1, presenter_host_v2, presenter_view_v2};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::rt;
use bmux_presenter::NavigationAction;
use bmux_presenter_plugin_api::{presenter_host_v1 as manage, presenter_view_v2 as view};
use bmux_presenter_runtime::{
    Action, Credential, Cursor, Host, HostConfig, HostError, InteractionMode, PROTOCOL_VERSION,
    Poll, Response, Scopes, Submission,
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

struct Managed {
    host: Host,
    source: PathBuf,
    run_id: String,
    participants: BTreeMap<String, Option<switchy_uuid::Uuid>>,
    _playbook_approval: Option<crate::playbook::Approval>,
}
type HostMap = Mutex<BTreeMap<String, Managed>>;

/// What trusted creation reads from the activation: the server's paths and
/// which playbook provider and services it has.
#[derive(Clone)]
struct ServiceEnvironment {
    paths: bmux_config::ConfigPaths,
    enabled_plugins: Vec<String>,
    services: Vec<String>,
}

/// Backend-instance authority, independent of other loaded instances.
#[derive(Default)]
pub(crate) struct ManagedHosts {
    hosts: Arc<HostMap>,
    environment: Mutex<Option<ServiceEnvironment>>,
}
impl ManagedHosts {
    /// Bind the server environment this instance was activated in.
    pub(crate) fn bind_environment(&self, context: &bmux_plugin_sdk::NativeLifecycleContext) {
        let connection = &context.connection;
        let environment = ServiceEnvironment {
            paths: bmux_config::ConfigPaths::new(
                connection.config_dir.clone().into(),
                connection.runtime_dir.clone().into(),
                connection.data_dir.clone().into(),
                connection.state_dir.clone().into(),
            ),
            enabled_plugins: context.enabled_plugins.clone(),
            services: context
                .services
                .iter()
                .map(|service| service.interface_id.clone())
                .collect(),
        };
        if let Ok(mut slot) = self.environment.lock() {
            *slot = Some(environment);
        }
    }

    fn environment(&self) -> bmux_error::Result<ServiceEnvironment> {
        self.environment
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or_else(|| bmux_error::err!("managed presentation provider is not activated"))
    }

    pub(crate) fn admit_retirement(&self) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
        let hosts = self.hosts.lock().map_err(|_| {
            bmux_plugin_sdk::PluginCommandError::unavailable(
                "managed host registry requires recovery",
            )
        })?;
        if hosts.is_empty() {
            Ok(())
        } else {
            Err(bmux_plugin_sdk::PluginCommandError::unavailable(
                "managed presentations remain active; explicitly stop them before retiring the backend",
            ))
        }
    }
}

/// Advance a managed host's owner until it is stopped. The task belongs to
/// the instance's scope and ends with it.
fn advance_managed(hosts: Weak<HostMap>, id: String) {
    drop(rt::spawn_named("presenter-managed-owner", async move {
        loop {
            rt::time::sleep(Duration::from_millis(50)).await;
            let Some(hosts) = hosts.upgrade() else {
                break;
            };
            let Ok(mut all) = hosts.lock() else {
                break;
            };
            let Some(managed) = all.get_mut(&id) else {
                break;
            };
            if let Err(error) = managed.host.advance_owner() {
                eprintln!("retained playbook update rejected: {error}");
            }
        }
    }));
}
pub(crate) fn build(
    source: &std::path::Path,
    public: bool,
    presenter: String,
    audience: Option<String>,
) -> bmux_error::Result<Host> {
    let loaded = crate::source::loaded(source)?;
    let owner = crate::owner::LinkedOwner::new(
        loaded.deck.clone(),
        &loaded.assets,
        crate::demo::linked_registry(),
    )?;
    build_with_owner(loaded, public, presenter, audience, owner)
}

fn build_with_owner(
    loaded: bmux_presenter_runtime::loader::LoadedDeck,
    public: bool,
    presenter: String,
    audience: Option<String>,
    owner: crate::owner::LinkedOwner,
) -> bmux_error::Result<Host> {
    let mut host = Host::new(
        loaded.deck,
        loaded.assets,
        HostConfig {
            public_audience: public,
            ..HostConfig::default()
        },
    )?;
    host.set_owner(Box::new(owner))?;
    let expires_at = Instant::now() + Duration::from_secs(24 * 60 * 60);
    host.add_credential(Credential {
        secret: presenter,
        scopes: Scopes {
            notes: true,
            navigate: true,
            demo_input: true,
            effects: true,
        },
        expires_at,
    })?;
    if let Some(secret) = audience {
        host.add_credential(Credential {
            secret,
            scopes: Scopes {
                notes: false,
                navigate: true,
                demo_input: true,
                effects: false,
            },
            expires_at,
        })?;
    }
    Ok(host)
}

pub(crate) fn build_trusted(
    source: &std::path::Path,
    public: bool,
    presenter: String,
    audience: Option<String>,
    environment: crate::playbook_live::DemoEnvironment,
) -> bmux_error::Result<Host> {
    let loaded = crate::source::loaded(source)?;
    let mut owner = crate::owner::LinkedOwner::new(
        loaded.deck.clone(),
        &loaded.assets,
        crate::demo::linked_registry(),
    )?;
    owner.configure_demos(environment)?;
    build_with_owner(loaded, public, presenter, audience, owner)
}
pub(crate) fn reload(
    host: &mut Host,
    loaded: bmux_presenter_runtime::loader::LoadedDeck,
) -> bmux_error::Result<()> {
    host.reload(loaded.deck, loaded.assets)?;
    Ok(())
}

/// Reload a managed host when its source changes, until it is stopped. The
/// task belongs to the instance's scope and ends with it.
///
/// The baseline fingerprint is taken before the task is spawned: a task that
/// first runs late (a loaded machine) would otherwise take an edit made in
/// the meantime as its baseline and never reload it.
fn watch_source(hosts: Weak<HostMap>, id: String, source: PathBuf) {
    let fingerprint = |path: &std::path::Path| {
        std::fs::metadata(path)
            .ok()
            .map(|metadata| (metadata.modified().ok(), metadata.len()))
    };
    let mut modified = fingerprint(&source);
    drop(rt::spawn_named("presenter-managed-reload", async move {
        loop {
            rt::time::sleep(Duration::from_millis(300)).await;
            let Some(registry) = hosts.upgrade() else {
                break;
            };
            if registry.lock().map_or(true, |all| !all.contains_key(&id)) {
                break;
            }
            drop(registry);
            let next = fingerprint(&source);
            if next == modified {
                continue;
            }
            // Prepare outside the owner lock. Invalid reload retains the old deck.
            let path = source.clone();
            let Ok(prepared) = rt::spawn_blocking(move || crate::source::loaded(&path)).await
            else {
                break;
            };
            modified = next;
            if let Ok(loaded) = prepared {
                let Some(registry) = hosts.upgrade() else {
                    break;
                };
                let Ok(mut all) = registry.lock() else {
                    break;
                };
                let Some(host) = all.get_mut(&id) else {
                    break;
                };
                if let Err(error) = reload(&mut host.host, loaded) {
                    eprintln!("Reload rejected; retaining last valid deck: {error}");
                }
            }
        }
    }));
}

fn access<T>(
    registry: &HostMap,
    caller: Option<switchy_uuid::Uuid>,
    host_id: &str,
    participant: &str,
    operation: impl FnOnce(&mut Host) -> Result<T, HostError>,
) -> Result<T, view::Error> {
    if caller.is_none() {
        return Err(view::Error::Authentication);
    }
    let mut hosts = registry.lock().map_err(|_| view::Error::Invalid)?;
    let managed = hosts.get_mut(host_id).ok_or(view::Error::NotFound)?;
    if managed.participants.get(participant) != Some(&caller) {
        return Err(view::Error::Authentication);
    }
    operation(&mut managed.host).map_err(error)
}

impl ManagedHosts {
    /// Register a built host and start advancing (and, with `live_reload`,
    /// watching) it.
    fn admit(
        &self,
        mut host: Host,
        source: PathBuf,
        presenter: &str,
        live_reload: bool,
        advance: bool,
        approval: Option<crate::playbook::Approval>,
    ) -> bmux_error::Result<manage::HostInfo> {
        let participant = host.authenticate(
            PROTOCOL_VERSION,
            Some(presenter),
            InteractionMode::ReceiveOnly,
        )?;
        let run_id = host.cursor(&participant)?.run_id;
        host.disconnect(&participant);
        let id = switchy_uuid::Uuid::new_v4().to_string();
        let info = manage::HostInfo {
            id: id.clone(),
            run_id: run_id.clone(),
            source: source.to_string_lossy().into_owned(),
        };
        let mut all = self
            .hosts
            .lock()
            .map_err(|_| bmux_error::err!("host registry poisoned"))?;
        bmux_error::ensure!(all.len() < 16, "managed host limit exceeded");
        all.insert(
            id.clone(),
            Managed {
                host,
                source: source.clone(),
                run_id,
                participants: BTreeMap::new(),
                _playbook_approval: approval,
            },
        );
        drop(all);
        if advance {
            advance_managed(Arc::downgrade(&self.hosts), id.clone());
        }
        if live_reload {
            watch_source(Arc::downgrade(&self.hosts), id, source);
        }
        Ok(info)
    }

    fn start_trusted(
        &self,
        source: &str,
        public_read: bool,
        presenter: String,
        audience: Option<String>,
        live_reload: bool,
        allow_playbooks: bool,
    ) -> bmux_error::Result<manage::HostInfo> {
        let environment = if allow_playbooks {
            let environment = self.environment()?;
            bmux_error::ensure!(
                environment
                    .enabled_plugins
                    .iter()
                    .any(|plugin| plugin == "bmux.playbook"),
                "managed presentation requires unavailable playbook provider; no local fallback"
            );
            for interface in ["playbook-commands", "playbook-state"] {
                bmux_error::ensure!(
                    environment
                        .services
                        .iter()
                        .any(|service| service == interface),
                    "managed presentation requires unavailable playbook service {interface}; no local fallback"
                );
            }
            Some(environment)
        } else {
            None
        };
        let source = std::fs::canonicalize(source)?;
        let loaded = crate::source::loaded(&source)?;
        let approval = allow_playbooks
            .then(|| crate::playbook::Approval::prepare(&source, &loaded.deck))
            .transpose()?;
        let host = if let (Some(approval), Some(environment)) = (approval.clone(), environment) {
            let attempts_root = environment.paths.state_dir.join("presenter-playbooks");
            std::fs::create_dir_all(&attempts_root)?;
            let environment = crate::playbook_live::DemoEnvironment {
                paths: environment.paths,
                approval,
                executable: std::env::current_exe()?,
                attempts_root,
                runtime: rt::RuntimeContext::capture().ok_or_else(|| {
                    bmux_error::err!("host runtime unavailable for demo execution")
                })?,
            };
            build_trusted(
                &source,
                public_read,
                presenter.clone(),
                audience,
                environment,
            )?
        } else {
            build(&source, public_read, presenter.clone(), audience)?
        };
        self.admit(host, source, &presenter, live_reload, true, approval)
    }
}

impl presenter_host_v2::v1::PresenterHostV2 for crate::PresenterPlugin {
    fn start(
        &self,
        _cx: &Call,
        source: String,
        public_read: bool,
        presenter_credential: String,
        audience_credential: Option<String>,
        live_reload: bool,
        allow_playbooks: bool,
    ) -> impl Future<Output = author::Result<Result<manage::HostInfo, String>>> + Send {
        let result = self
            .managed
            .start_trusted(
                &source,
                public_read,
                presenter_credential,
                audience_credential,
                live_reload,
                allow_playbooks,
            )
            .map_err(|error| error.to_string());
        std::future::ready(Ok(result))
    }
}

impl presenter_host_v1::v1::PresenterHostV1 for crate::PresenterPlugin {
    fn start(
        &self,
        _cx: &Call,
        source: String,
        public_read: bool,
        presenter_credential: String,
        audience_credential: Option<String>,
        live_reload: bool,
    ) -> impl Future<Output = author::Result<Result<manage::HostInfo, String>>> + Send {
        let result = (|| -> bmux_error::Result<manage::HostInfo> {
            let source = std::fs::canonicalize(&source)?;
            let host = build(
                &source,
                public_read,
                presenter_credential.clone(),
                audience_credential,
            )?;
            self.managed.admit(
                host,
                source,
                &presenter_credential,
                live_reload,
                false,
                None,
            )
        })()
        .map_err(|error| error.to_string());
        std::future::ready(Ok(result))
    }

    fn list(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<manage::HostInfo>>> + Send {
        let listed = self
            .managed
            .hosts
            .lock()
            .map(|all| {
                all.iter()
                    .map(|(id, managed)| manage::HostInfo {
                        id: id.clone(),
                        run_id: managed.run_id.clone(),
                        source: managed.source.to_string_lossy().into_owned(),
                    })
                    .collect()
            })
            .map_err(|_| author::Error::failed("host registry poisoned"));
        std::future::ready(listed)
    }

    fn reload(
        &self,
        _cx: &Call,
        host_id: String,
    ) -> impl Future<Output = author::Result<Result<(), String>>> + Send {
        let result = (|| -> bmux_error::Result<()> {
            let mut all = self
                .managed
                .hosts
                .lock()
                .map_err(|_| bmux_error::err!("host registry poisoned"))?;
            let managed = all
                .get_mut(&host_id)
                .ok_or_else(|| bmux_error::err!("host not found"))?;
            let loaded = crate::source::loaded(&managed.source)?;
            reload(&mut managed.host, loaded)?;
            Ok(())
        })()
        .map_err(|error| error.to_string());
        std::future::ready(Ok(result))
    }

    async fn stop(&self, _cx: &Call, host_id: String) -> author::Result<Result<(), String>> {
        let hosts = &self.managed.hosts;
        let removed = hosts
            .lock()
            .map_err(|error| error.to_string())
            .and_then(|mut all| {
                all.remove(&host_id)
                    .ok_or_else(|| "host not found".to_owned())
            });
        let mut managed = match removed {
            Ok(managed) => managed,
            Err(error) => return Ok(Err(error)),
        };
        // The registry lock is released before the await. This lifecycle
        // command owns the removed host until cleanup is acknowledged;
        // synchronous Owner callbacks still never block on network IO.
        if let Err(error) = managed.host.shutdown_owner().await {
            let restored = hosts
                .lock()
                .map(|mut all| {
                    all.insert(host_id, managed);
                })
                .map_err(|error| error.to_string());
            return Ok(restored.and(Err(format!(
                "host retained: cleanup not acknowledged: {error}"
            ))));
        }
        Ok(Ok(()))
    }
}

impl presenter_view_v2::v1::PresenterViewV2 for crate::PresenterPlugin {
    fn authenticate(
        &self,
        cx: &Call,
        host_id: String,
        credential: Option<String>,
        mode: view::InteractionMode,
    ) -> impl Future<Output = author::Result<Result<view::Participant, view::Error>>> + Send {
        let caller = cx.caller_client_id();
        let result = (|| -> Result<view::Participant, view::Error> {
            if caller.is_none() {
                return Err(view::Error::Authentication);
            }
            let mut all = self
                .managed
                .hosts
                .lock()
                .map_err(|_| view::Error::Invalid)?;
            let managed = all.get_mut(&host_id).ok_or(view::Error::NotFound)?;
            let id = managed
                .host
                .authenticate(PROTOCOL_VERSION, credential.as_deref(), self::mode(mode))
                .map_err(error)?;
            let cursor = managed.host.cursor(&id).map_err(error)?;
            let next_action_id = managed.host.next_action_id(&id).map_err(error)?;
            managed.participants.insert(id.clone(), caller);
            Ok(view::Participant {
                id,
                cursor: wire_cursor(cursor),
                mode,
                next_action_id,
            })
        })();
        std::future::ready(Ok(result))
    }

    fn poll(
        &self,
        cx: &Call,
        host_id: String,
        participant_id: String,
        cursor: Option<view::Cursor>,
    ) -> impl Future<Output = author::Result<Result<view::Poll, view::Error>>> + Send {
        let previous = cursor.map(runtime_cursor);
        let result = access(
            &self.managed.hosts,
            cx.caller_client_id(),
            &host_id,
            &participant_id,
            |host| host.poll(&participant_id, previous.as_ref()),
        )
        .and_then(project_poll);
        std::future::ready(Ok(result))
    }

    fn snapshot(
        &self,
        cx: &Call,
        host_id: String,
        participant_id: String,
    ) -> impl Future<Output = author::Result<Result<view::Snapshot, view::Error>>> + Send {
        let result = access(
            &self.managed.hosts,
            cx.caller_client_id(),
            &host_id,
            &participant_id,
            |host| host.snapshot(&participant_id),
        )
        .and_then(|snapshot| {
            match project_poll(Poll::Snapshot {
                resync: true,
                snapshot: Box::new(snapshot),
            })? {
                view::Poll::Snapshot { snapshot, .. } => Ok(snapshot),
                view::Poll::Unchanged { .. } => Err(view::Error::Invalid),
            }
        });
        std::future::ready(Ok(result))
    }

    fn submit(
        &self,
        cx: &Call,
        host_id: String,
        participant_id: String,
        action_id: u64,
        expected: view::Cursor,
        action: view::Action,
    ) -> impl Future<Output = author::Result<Result<view::Acknowledgment, view::Error>>> + Send
    {
        let submission = Submission {
            expected: runtime_cursor(expected),
            action: self::action(action),
            action_id,
        };
        let result = access(
            &self.managed.hosts,
            cx.caller_client_id(),
            &host_id,
            &participant_id,
            |host| host.submit(&participant_id, submission),
        )
        .map(|ack| view::Acknowledgment {
            action_id: ack.action_id,
            cursor: wire_cursor(ack.cursor),
            outcome: ack.outcome,
        });
        std::future::ready(Ok(result))
    }

    fn asset(
        &self,
        cx: &Call,
        host_id: String,
        participant_id: String,
        id: String,
        offset: u64,
        length: u32,
    ) -> impl Future<Output = author::Result<Result<view::AssetChunk, view::Error>>> + Send {
        let result = access(
            &self.managed.hosts,
            cx.caller_client_id(),
            &host_id,
            &participant_id,
            |host| {
                host.asset(
                    &participant_id,
                    &id,
                    usize::try_from(offset).map_err(|_| HostError::Limit)?,
                    usize::try_from(length).map_err(|_| HostError::Limit)?,
                )
            },
        )
        .and_then(|response| match response {
            Response::Asset {
                id,
                offset,
                total,
                bytes,
            } => Ok(view::AssetChunk {
                id,
                offset: offset as u64,
                total: total as u64,
                data: bytes,
            }),
            _ => Err(view::Error::Invalid),
        });
        std::future::ready(Ok(result))
    }

    fn leave(
        &self,
        cx: &Call,
        host_id: String,
        participant_id: String,
    ) -> impl Future<Output = author::Result<()>> + Send {
        let caller = cx.caller_client_id();
        let hosts = &self.managed.hosts;
        let _ = access(hosts, caller, &host_id, &participant_id, |host| {
            host.disconnect(&participant_id);
            Ok(())
        });
        if let Ok(mut all) = hosts.lock()
            && let Some(managed) = all.get_mut(&host_id)
            && managed.participants.get(&participant_id) == Some(&caller)
        {
            managed.participants.remove(&participant_id);
        }
        std::future::ready(Ok(()))
    }
}

pub(crate) fn mode(value: view::InteractionMode) -> InteractionMode {
    match value {
        view::InteractionMode::ReceiveOnly => InteractionMode::ReceiveOnly,
        view::InteractionMode::SubmitOnly => InteractionMode::SubmitOnly,
        view::InteractionMode::Shared => InteractionMode::Shared,
        view::InteractionMode::Independent => InteractionMode::Independent,
    }
}
fn wire_cursor(v: Cursor) -> view::Cursor {
    view::Cursor {
        run_id: v.run_id,
        deck_revision: v.deck_revision,
        revision: v.revision,
    }
}
fn runtime_cursor(v: view::Cursor) -> Cursor {
    Cursor {
        run_id: v.run_id,
        deck_revision: v.deck_revision,
        revision: v.revision,
    }
}
fn error(e: HostError) -> view::Error {
    match e {
        HostError::Authentication => view::Error::Authentication,
        HostError::Unauthorized => view::Error::Unauthorized,
        HostError::Version => view::Error::ProtocolVersion,
        HostError::Limit => view::Error::Limit,
        HostError::Stale => view::Error::Stale,
        HostError::NotFound => view::Error::NotFound,
        HostError::Invalid | HostError::Diagram { .. } => view::Error::Invalid,
        HostError::ActionConflict => view::Error::ActionConflict,
        HostError::OutcomeEvicted => view::Error::OutcomeEvicted,
        HostError::ActionSequence => view::Error::ActionSequence,
        HostError::EffectUncertain => view::Error::EffectUncertain,
    }
}
fn project_poll(poll: Poll) -> Result<view::Poll, view::Error> {
    Ok(match poll {
        Poll::Unchanged(cursor) => view::Poll::Unchanged {
            cursor: wire_cursor(cursor),
        },
        Poll::Snapshot {
            resync,
            snapshot: s,
        } => view::Poll::Snapshot {
            resync,
            snapshot: view::Snapshot {
                cursor: wire_cursor(s.cursor),
                public_deck_json: serde_json::to_vec(&s.deck.public())
                    .map_err(|_| view::Error::Invalid)?,
                slide_id: s.state.slide_id.map(|id| id.as_str().to_owned()),
                reveal_step: s.state.reveal_step,
                notes: s.notes,
                surfaces_json: serde_json::to_vec(&s.surfaces).map_err(|_| view::Error::Invalid)?,
                assets_json: serde_json::to_vec(&s.assets).map_err(|_| view::Error::Invalid)?,
            },
        },
    })
}
fn action(value: view::Action) -> Action {
    match value {
        view::Action::Next => Action::Navigate(NavigationAction::Next),
        view::Action::Previous => Action::Navigate(NavigationAction::Previous),
        view::Action::First => Action::Navigate(NavigationAction::First),
        view::Action::Last => Action::Navigate(NavigationAction::Last),
        view::Action::GoTo { slide_id } => {
            Action::Navigate(NavigationAction::GoTo(slide_id.into()))
        }
        view::Action::DemoInput {
            surface_id,
            surface_revision,
            x,
            y,
            input,
        } => Action::DemoInput(bmux_presenter_runtime::SurfaceInput {
            surface_id,
            surface_revision,
            x,
            y,
            input,
        }),
        view::Action::Effect { name, input } => Action::Effect { name, input },
    }
}

#[cfg(test)]
mod definition_tests {
    #[test]
    fn managed_authority_is_not_shared_between_loaded_instances() {
        let first = super::ManagedHosts::default();
        let second = super::ManagedHosts::default();
        assert!(!std::sync::Arc::ptr_eq(&first.hosts, &second.hosts));
        assert!(first.admit_retirement().is_ok());
        assert!(second.admit_retirement().is_ok());
        // Trusted creation reads only the environment its own activation bound.
        assert!(first.environment().is_err());
    }
}

#[cfg(test)]
include!("service_tests.rs");
