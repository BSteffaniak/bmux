//! Generated service endpoints call Host directly. Participant IDs are bound to
//! the authenticated BMUX connection, never accepted as bearer credentials.
use bmux_plugin_sdk::{NativeServiceContext, ServiceResponse};
use bmux_presenter::NavigationAction;
use bmux_presenter_plugin_api::{
    presenter_host_v1 as manage, presenter_host_v2 as trusted_manage, presenter_view_v2 as view,
};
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

/// Backend-instance authority, independent of other loaded instances.
#[derive(Default)]
pub(crate) struct ManagedHosts {
    hosts: Arc<HostMap>,
    /// The host's runtime, captured at activation. Plugins never build one.
    runtime: Mutex<Option<switchy_async::runtime::Handle>>,
}
impl ManagedHosts {
    /// Bind the runtime the host activated this instance on.
    pub(crate) fn bind_runtime(&self, runtime: Option<switchy_async::runtime::Handle>) {
        if let Ok(mut slot) = self.runtime.lock() {
            *slot = runtime;
        }
    }

    /// The host runtime demo work runs on: the one bound at activation, or
    /// the runtime the current call is running on.
    fn runtime(&self) -> bmux_error::Result<switchy_async::runtime::Handle> {
        self.runtime
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .or_else(|| switchy_async::runtime::Handle::try_current().ok())
            .ok_or_else(|| bmux_error::err!("host runtime unavailable for demo execution"))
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

fn advance_managed(hosts: Weak<HostMap>, id: String) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(50));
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
    });
}
fn transport(error: impl ToString) -> ServiceResponse {
    ServiceResponse::error("presentation_failed", error.to_string())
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

fn watch_source(hosts: Weak<HostMap>, id: String, source: PathBuf) {
    std::thread::spawn(move || {
        let fingerprint = |path: &std::path::Path| {
            std::fs::metadata(path)
                .ok()
                .map(|metadata| (metadata.modified().ok(), metadata.len()))
        };
        let mut modified = fingerprint(&source);
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let Some(registry) = hosts.upgrade() else {
                break;
            };
            let hosts = || registry.as_ref();
            if hosts().lock().map_or(true, |all| !all.contains_key(&id)) {
                break;
            }
            let next = fingerprint(&source);
            if next == modified {
                continue;
            }
            // Prepare outside the owner lock. Invalid reload retains the old deck.
            let prepared = crate::source::loaded(&source);
            modified = next;
            if let Ok(loaded) = prepared {
                let Ok(mut all) = hosts().lock() else {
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
    });
}

fn access<T>(
    registry: &HostMap,
    ctx: &NativeServiceContext,
    host_id: &str,
    participant: &str,
    operation: impl FnOnce(&mut Host) -> Result<T, HostError>,
) -> Result<T, view::Error> {
    if ctx.caller_client_id.is_none() {
        return Err(view::Error::Authentication);
    }
    let mut hosts = registry.lock().map_err(|_| view::Error::Invalid)?;
    let managed = hosts.get_mut(host_id).ok_or(view::Error::NotFound)?;
    if managed.participants.get(participant) != Some(&ctx.caller_client_id) {
        return Err(view::Error::Authentication);
    }
    operation(&mut managed.host).map_err(error)
}

pub(crate) fn invoke(registry: &ManagedHosts, context: &NativeServiceContext) -> ServiceResponse {
    let hosts = || registry.hosts.as_ref();
    let watch_source = |id, source| watch_source(Arc::downgrade(&registry.hosts), id, source);
    bmux_plugin_sdk::route_service!(context, {
        "presenter-host-v2", "start" => |r: trusted_manage::client::StartRequest, ctx| {
            let result = (|| -> bmux_error::Result<manage::HostInfo> {
                if r.allow_playbooks {
                    bmux_error::ensure!(ctx.enabled_plugins.iter().any(|plugin| plugin == "bmux.playbook"),
                        "managed presentation requires unavailable playbook provider; no local fallback");
                    for interface in ["playbook-commands", "playbook-state"] {
                        bmux_error::ensure!(ctx.services.iter().any(|service| service.interface_id == interface),
                            "managed presentation requires unavailable playbook service {interface}; no local fallback");
                    }
                }
                let source = std::fs::canonicalize(&r.source)?;
                let loaded = crate::source::loaded(&source)?;
                let approval = r.allow_playbooks.then(|| crate::playbook::Approval::prepare(&source, &loaded.deck)).transpose()?;
                let secret = r.presenter_credential;
                let mut host = if let Some(approval) = approval.clone() {
                    let paths = bmux_config::ConfigPaths::new(ctx.connection.config_dir.clone().into(), ctx.connection.runtime_dir.clone().into(), ctx.connection.data_dir.clone().into(), ctx.connection.state_dir.clone().into());
                    let attempts_root = paths.state_dir.join("presenter-playbooks");
                    std::fs::create_dir_all(&attempts_root)?;
                    let environment = crate::playbook_live::DemoEnvironment { paths, approval, executable: std::env::current_exe()?, attempts_root, runtime: registry.runtime()? };
                    build_trusted(&source, r.public_read, secret.clone(), r.audience_credential, environment)?
                } else { build(&source, r.public_read, secret.clone(), r.audience_credential)? };
                let participant = host.authenticate(PROTOCOL_VERSION, Some(&secret), InteractionMode::ReceiveOnly)?;
                let run_id = host.cursor(&participant)?.run_id;
                host.disconnect(&participant);
                let id = switchy_uuid::Uuid::new_v4().to_string();
                let info = manage::HostInfo { id: id.clone(), run_id: run_id.clone(), source: source.to_string_lossy().into_owned() };
                let mut all = hosts().lock().map_err(|_| bmux_error::err!("host registry poisoned"))?;
                bmux_error::ensure!(all.len() < 16, "managed host limit exceeded");
                all.insert(id.clone(), Managed { host, source: source.clone(), run_id, participants: BTreeMap::new(), _playbook_approval: approval });
                drop(all);
                advance_managed(Arc::downgrade(&registry.hosts), id.clone());
                if r.live_reload { watch_source(id, source); }
                Ok(info)
            })().map_err(|error| error.to_string());
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-host-v1", "start" => |r: manage::client::StartRequest, _ctx| {
            let result = (|| -> bmux_error::Result<manage::HostInfo> {
                let source = std::fs::canonicalize(&r.source)?;
                let secret = r.presenter_credential;
                let mut host = build(&source, r.public_read, secret.clone(), r.audience_credential)?;
                let p = host.authenticate(PROTOCOL_VERSION, Some(&secret), InteractionMode::ReceiveOnly)?;
                let run_id = host.cursor(&p)?.run_id;
                host.disconnect(&p);
                let id = switchy_uuid::Uuid::new_v4().to_string();
                let mut all = hosts().lock().map_err(|_| bmux_error::err!("host registry poisoned"))?;
                bmux_error::ensure!(all.len() < 16, "managed host limit exceeded");
                let info = manage::HostInfo { id: id.clone(), run_id: run_id.clone(), source: source.to_string_lossy().into_owned() };
                all.insert(id.clone(), Managed { host, source: source.clone(), run_id, participants: BTreeMap::new(), _playbook_approval: None });
                if r.live_reload { watch_source(id, source); }
                Ok(info)
            })().map_err(|e| e.to_string());
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-host-v1", "list" => |(): (), _ctx| {
            let all = hosts().lock().map_err(transport)?;
            Ok::<_, ServiceResponse>(all.iter().map(|(id, h)| manage::HostInfo { id: id.clone(), run_id: h.run_id.clone(), source: h.source.to_string_lossy().into_owned() }).collect::<Vec<_>>())
        },
        "presenter-host-v1", "reload" => |r: manage::client::ReloadRequest, _ctx| {
            let result = (|| -> bmux_error::Result<()> {
                let mut all = hosts().lock().map_err(|_| bmux_error::err!("host registry poisoned"))?;
                let h = all.get_mut(&r.host_id).ok_or_else(|| bmux_error::err!("host not found"))?;
                let loaded = crate::source::loaded(&h.source)?;
                reload(&mut h.host, loaded)?;
                Ok(())
            })().map_err(|e| e.to_string());
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-host-v1", "stop" => |r: manage::client::StopRequest, _ctx| {
            let result = (|| -> Result<(), String> {
                let runtime = registry.runtime().map_err(|error| error.to_string())?;
                let mut managed = hosts().lock().map_err(|error| error.to_string())?
                    .remove(&r.host_id).ok_or("host not found")?;
                // Release the registry lock before any await. This lifecycle
                // command owns the removed host until cleanup is acknowledged;
                // synchronous Owner callbacks still never block on network IO.
                let (managed, settled) = std::thread::spawn(move || {
                    let settled = runtime.block_on(managed.host.shutdown_owner());
                    (managed, settled)
                }).join().map_err(|_| "host cleanup task panicked; settlement unknown".to_owned())?;
                if let Err(error) = settled {
                    hosts().lock().map_err(|error| error.to_string())?.insert(r.host_id, managed);
                    return Err(format!("host retained: cleanup not acknowledged: {error}"));
                }
                Ok(())
            })();
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "authenticate" => |r: view::client::AuthenticateRequest, ctx| {
            let result = (|| -> Result<view::Participant, view::Error> {
                if ctx.caller_client_id.is_none() { return Err(view::Error::Authentication); }
                let mut all = hosts().lock().map_err(|_| view::Error::Invalid)?;
                let h = all.get_mut(&r.host_id).ok_or(view::Error::NotFound)?;
                let mode = mode(r.mode);
                let id = h.host.authenticate(PROTOCOL_VERSION, r.credential.as_deref(), mode).map_err(error)?;
                let cursor = h.host.cursor(&id).map_err(error)?;
                let next_action_id = h.host.next_action_id(&id).map_err(error)?;
                h.participants.insert(id.clone(), ctx.caller_client_id);
                Ok(view::Participant { id, cursor: wire_cursor(cursor), mode: r.mode, next_action_id })
            })();
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "poll" => |r: view::client::PollRequest, ctx| {
            let previous = r.cursor.map(runtime_cursor);
            let result = access(&registry.hosts, ctx, &r.host_id, &r.participant_id, |host| host.poll(&r.participant_id, previous.as_ref())).and_then(project_poll);
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "snapshot" => |r: view::client::SnapshotRequest, ctx| {
            let result = access(&registry.hosts, ctx, &r.host_id, &r.participant_id, |host| host.snapshot(&r.participant_id))
                .and_then(|snapshot| match project_poll(Poll::Snapshot { resync: true, snapshot: Box::new(snapshot) })? {
                    view::Poll::Snapshot { snapshot, .. } => Ok(snapshot), _ => Err(view::Error::Invalid),
                });
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "submit" => |r: view::client::SubmitRequest, ctx| {
            let submission = Submission { expected: runtime_cursor(r.expected), action: action(r.action), action_id: r.action_id };
            let result = access(&registry.hosts, ctx, &r.host_id, &r.participant_id, |host| host.submit(&r.participant_id, submission))
                .map(|ack| view::Acknowledgment { action_id: ack.action_id, cursor: wire_cursor(ack.cursor), outcome: ack.outcome });
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "asset" => |r: view::client::AssetRequest, ctx| {
            let result = access(&registry.hosts, ctx, &r.host_id, &r.participant_id, |host| {
                host.asset(&r.participant_id, &r.id, usize::try_from(r.offset).map_err(|_| HostError::Limit)?, usize::try_from(r.length).map_err(|_| HostError::Limit)?)
            }).and_then(|response| match response {
                Response::Asset { id, offset, total, bytes } => Ok(view::AssetChunk { id, offset: offset as u64, total: total as u64, data: bytes }),
                _ => Err(view::Error::Invalid),
            });
            Ok::<_, ServiceResponse>(result)
        },
        "presenter-view-v2", "leave" => |r: view::client::LeaveRequest, ctx| {
            let _ = access(&registry.hosts, ctx, &r.host_id, &r.participant_id, |host| { host.disconnect(&r.participant_id); Ok(()) });
            if let Ok(mut all) = hosts().lock() && let Some(h) = all.get_mut(&r.host_id) && h.participants.get(&r.participant_id) == Some(&ctx.caller_client_id) { h.participants.remove(&r.participant_id); }
            Ok::<_, ServiceResponse>(())
        }
    })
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
    }

    #[test]
    fn each_instance_uses_only_the_runtime_it_was_activated_on() {
        let host = switchy_async::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let first = super::ManagedHosts::default();
        let second = super::ManagedHosts::default();
        first.bind_runtime(Some(host.handle().clone()));
        assert!(first.runtime().is_ok());
        // No process-wide executor stands in for an unbound instance.
        assert!(second.runtime().is_err());
    }
}

#[cfg(test)]
include!("service_tests.rs");
