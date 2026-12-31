#[path = "checked_service_tests.rs"]
mod checked_service_tests;

use super::*;
use crate::{DecorationPlugin, State};
use bmux_attach_layout_protocol::attach_layout_protocol::AttachSurfaceSummary;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    ApiVersion, CancellationToken, HostConnectionInfo, HostMetadata, HostScope, ProviderId,
    RegisteredService, ServiceRequest,
};

#[test]
fn transport_liveness_reclaims_disconnected_owner_without_clients_plugin() {
    let registration = std::cell::Cell::new(Some(true));
    let registry = ViewRegistry::default();
    let caller = id(4001);
    let shared = SharedState::default();
    let entry = registry.entry(caller, &shared).unwrap();
    // No lifecycle facade, enabled-plugin list, or idle-time renewal exists.
    reap_disconnected(&registry.entries, |_| registration.get());
    assert!(registry.entries.lock().unwrap().contains_key(&caller));
    assert!(!entry.lock().unwrap().closed);
    registration.set(None);
    reap_disconnected(&registry.entries, |_| registration.get());
    assert!(registry.entries.lock().unwrap().contains_key(&caller));
    assert!(!entry.lock().unwrap().closed);
    registration.set(Some(false));
    reap_disconnected(&registry.entries, |_| registration.get());
    assert!(!registry.entries.lock().unwrap().contains_key(&caller));
    let entry = entry.lock().unwrap();
    assert!(entry.closed);
    assert!(*entry.state.runtime.stopped.borrow());
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}
fn context(
    caller: Option<Uuid>,
    interface: &str,
    operation: &str,
    payload: Vec<u8>,
) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: "bmux.decoration".into(),
        request: ServiceRequest {
            caller_plugin_id: "bmux.theme".into(),
            service: RegisteredService {
                capability: HostScope::new("bmux.decoration.write").unwrap(),
                kind: ServiceKind::Command,
                interface_id: interface.into(),
                provider: ProviderId::Plugin("bmux.decoration".into()),
            },
            operation: operation.into(),
            payload,
        },
        required_capabilities: [].into(),
        provided_capabilities: [].into(),
        services: [].into(),
        available_capabilities: [].into(),
        enabled_plugins: [].into(),
        plugin_search_roots: [].into(),
        host: HostMetadata {
            product_name: "test".into(),
            product_version: "test".into(),
            plugin_api_version: ApiVersion::new(1, 0),
            plugin_abi_version: ApiVersion::new(1, 0),
        },
        connection: HostConnectionInfo {
            config_dir: String::new(),
            config_dir_candidates: vec![],
            runtime_dir: String::new(),
            data_dir: String::new(),
            state_dir: String::new(),
        },
        settings: None,
        plugin_settings_map: BTreeMap::new().into(),
        caller_client_id: caller,
        cancellation: CancellationToken::default(),
        host_service_port: None,
        host_kernel_bridge: None,
    }
}
fn call<T: serde::Serialize>(
    plugin: &DecorationPlugin,
    caller: Uuid,
    interface: &str,
    operation: &str,
    payload: &T,
) -> ServiceResponse {
    dispatch(
        plugin,
        Some(caller),
        interface,
        operation,
        &encode_service_message(payload).unwrap(),
    )
}

/// The personal-view operations the generated providers run, called the way
/// their bodies call them (with the theme coordinator as calling plugin) and
/// answered as a service response.
fn dispatch(
    plugin: &DecorationPlugin,
    caller: Option<Uuid>,
    interface: &str,
    operation: &str,
    payload: &[u8],
) -> ServiceResponse {
    fn respond<T: serde::Serialize>(result: Result<T, String>) -> ServiceResponse {
        match result {
            Ok(value) => ServiceResponse::ok(encode_service_message(&value).unwrap()),
            Err(message) => ServiceResponse::error("provider_failed", message),
        }
    }
    fn decode<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, String> {
        decode_service_message(payload).map_err(|error| error.to_string())
    }
    let (views, state) = (&plugin.views, &plugin.state);
    let input = bmux_decoration_plugin_api::decoration_input_hooks::INTERFACE_ID;
    match (interface, operation) {
        ("decoration-view-v1", "update-layout") => respond(
            decode(payload).and_then(|request| views.update_layout_for(caller, state, request)),
        ),
        ("decoration-view-v1", "scene") => respond(views.scene_for(caller, state)),
        ("decoration-view-v1", "close") => respond(
            decode::<view::CloseRequest>(payload)
                .and_then(|request| views.close_for(caller, state, request.lifetime)),
        ),
        ("decoration-commands", "apply-view-theme-extension") => {
            respond(decode(payload).and_then(|request| {
                views.apply_theme_for(caller, state, request, &crate::ScriptHostAccess::default())
            }))
        }
        ("decoration-commands", "checkpoint-view-script-state") => respond(views.checkpoint_for(
            caller,
            Some("bmux.theme"),
            state,
            ViewCheckpoint::Checkpoint,
        )),
        (interface, "handle-input") if interface == input.as_str() => {
            respond(
                decode::<
                    bmux_decoration_plugin_api::decoration_input_hooks::client::HandleInputRequest,
                >(payload)
                .and_then(|request| views.handle_input_for(caller, state, request.event)),
            )
        }
        other => panic!("not a personal view operation: {other:?}"),
    }
}
fn layout(lifetime: Uuid, pane: Uuid, width: u16, revision: u64) -> view::UpdateLayoutRequest {
    let rect = crate::Rect {
        x: 0,
        y: 0,
        w: width,
        h: 8,
    };
    view::UpdateLayoutRequest {
        lifetime,
        revision,
        focused_pane_id: Some(pane),
        surfaces: vec![AttachSurfaceSummary {
            surface_id: pane,
            pane_id: Some(pane),
            rect: rect.clone(),
            content_rect: rect,
            visible: true,
        }],
    }
}
fn scene(plugin: &DecorationPlugin, caller: Uuid) -> crate::DecorationScene {
    let response = call(plugin, caller, "decoration-view-v1", "scene", &());
    decode_service_message(&response.payload).unwrap()
}

#[test]
fn caller_layout_focus_theme_checkpoint_and_lifetime_are_isolated() {
    let plugin = DecorationPlugin::new();
    let a = id(801);
    let b = id(802);
    let pane = id(803);
    let life_a = id(804);
    let life_b = id(805);
    let missing = dispatch(
        &plugin,
        None,
        "decoration-view-v1",
        "scene",
        &encode_service_message(&()).unwrap(),
    );
    assert!(missing.error.is_some());
    for (caller, life, width) in [(a, life_a, 20), (b, life_b, 40)] {
        let response = call(
            &plugin,
            caller,
            "decoration-view-v1",
            "update-layout",
            &layout(life, pane, width, 1),
        );
        assert_eq!(
            decode_service_message::<Result<(), String>>(&response.payload).unwrap(),
            Ok(())
        );
    }
    let before_b = scene(&plugin, b);
    assert_eq!(scene(&plugin, a).surfaces[&pane].rect.w, 20);
    assert_eq!(before_b.surfaces[&pane].rect.w, 40);
    let apply = commands::ApplyViewThemeExtensionRequest {
        toml: "border = 'double'".into(),
        config_dir_candidates: vec![],
    };
    let _ = call(
        &plugin,
        a,
        "decoration-commands",
        "apply-view-theme-extension",
        &apply,
    );
    let response = call(
        &plugin,
        a,
        "decoration-commands",
        "checkpoint-view-script-state",
        &(),
    );
    assert!(response.error.is_none());
    assert_eq!(scene(&plugin, b), before_b);
    let old_revision = scene(&plugin, a).revision;
    let close = call(
        &plugin,
        a,
        "decoration-view-v1",
        "close",
        &view::CloseRequest { lifetime: life_a },
    );
    assert_eq!(
        decode_service_message::<Result<(), String>>(&close.payload).unwrap(),
        Ok(())
    );
    let old = call(
        &plugin,
        a,
        "decoration-view-v1",
        "update-layout",
        &layout(life_a, pane, 22, 2),
    );
    assert!(
        decode_service_message::<Result<(), String>>(&old.payload)
            .unwrap()
            .is_err()
    );
    let _ = call(
        &plugin,
        a,
        "decoration-view-v1",
        "update-layout",
        &layout(id(806), pane, 24, 1),
    );
    assert!(scene(&plugin, a).revision > old_revision);
    assert_eq!(scene(&plugin, b), before_b);
}

#[test]
fn hiding_surface_preserves_explicit_pane_override() {
    let mut state = State::default();
    let pane = id(901);
    crate::set_pane_border_direct(&mut state, pane, crate::BorderStyle::Double);
    let request = layout(id(902), pane, 20, 1);
    crate::apply_attach_layout_snapshot(
        &mut state,
        &bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot {
            surfaces: request.surfaces,
            revision: 1,
        },
    );
    crate::apply_attach_layout_snapshot(
        &mut state,
        &bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot {
            surfaces: vec![],
            revision: 2,
        },
    );
    assert_eq!(state.panes[&pane].border, crate::BorderStyle::Double);
    assert!(state.geometry.is_empty());
}

#[test]
fn generated_versioned_input_dispatch_never_reaches_global_vm() {
    let plugin = DecorationPlugin::new();
    let interface = bmux_decoration_plugin_api::decoration_input_hooks::INTERFACE_ID;
    assert_eq!(interface.as_str(), "decoration-input-hooks/v3");
    // A malformed private request must fail decoding, never reach the shared
    // runtime.
    let response = dispatch(
        &plugin,
        Some(id(950)),
        interface.as_str(),
        "handle-input",
        &[],
    );
    assert!(response.error.is_some());
    assert!(plugin.build_scene().surfaces.is_empty());
}

#[test]
fn view_limit_is_explicit_not_live_state_eviction() {
    let registry = ViewRegistry::default();
    let shared = SharedState::default();
    let first = registry.entry(id(1000), &shared).unwrap();
    for n in 1..MAX_VIEWS {
        registry.entry(id(1000 + n as u128), &shared).unwrap();
    }
    assert!(registry.entry(id(2000), &shared).is_err());
    assert!(Arc::ptr_eq(
        &first,
        &registry.entry(id(1000), &shared).unwrap()
    ));
}

#[cfg(any(
    feature = "scripting-luajit",
    feature = "scripting-luau",
    feature = "scripting-lua54"
))]
// Not in simulator builds: every new generator there begins with the run's seed, so the hooks of
// both views are named alike.
#[cfg(not(feature = "simulator"))]
#[test]
fn two_valid_versioned_input_scripts_have_independent_vm_and_hooks() {
    use bmux_decoration_plugin_api::decoration_input_hooks::{self as wire, client};
    let dir = switchy_fs::tempdir().unwrap();
    let path = dir.path().join("view-input.lua");
    switchy_fs::sync::write(
        &path,
        r"
        local count = 0
        function decorate(message)
            if message.kind == 'input' then
                count = count + 1
                return { consumed = count % 2 == 1, surfaces = {} }
            end
            return { surfaces = {} }
        end
    ",
    )
    .unwrap();
    let plugin = DecorationPlugin::new();
    let a = id(3001);
    let b = id(3002);
    let toml = format!(
        "script = {:?}\n[input]\nkeys = ['x']\nscope = 'always'\n",
        path.to_string_lossy()
    );
    for caller in [a, b] {
        let response = call(
            &plugin,
            caller,
            "decoration-commands",
            "apply-view-theme-extension",
            &commands::ApplyViewThemeExtensionRequest {
                toml: toml.clone(),
                config_dir_candidates: vec![],
            },
        );
        let result: Result<(), crate::ValidationResult> =
            decode_service_message(&response.payload).unwrap();
        assert_eq!(result, Ok(()));
    }
    let hook_a = scene(&plugin, a).input_hooks[0].id.clone();
    let hook_b = scene(&plugin, b).input_hooks[0].id.clone();
    assert_ne!(hook_a, hook_b);
    let request = |hook_id: String| client::HandleInputRequest {
        event: wire::InputEvent {
            hook_id,
            event_kind: "key".into(),
            phase: "press".into(),
            button: None,
            key: Some("x".into()),
            col: None,
            row: None,
            wheel_delta: 0,
            modifiers: wire::InputModifiers {
                shift: false,
                alt: false,
                control: false,
                super_key: false,
                hyper: false,
                meta: false,
            },
            focused_pane: None,
            hovered_pane: None,
        },
    };
    let interface = wire::INTERFACE_ID;
    let foreign = call(
        &plugin,
        b,
        interface.as_str(),
        "handle-input",
        &request(hook_a.clone()),
    );
    assert!(foreign.error.is_some());
    for (caller, hook, expected) in [
        (a, hook_a.clone(), true),
        (a, hook_a, false),
        (b, hook_b, true),
    ] {
        let response = call(
            &plugin,
            caller,
            interface.as_str(),
            "handle-input",
            &request(hook),
        );
        assert!(response.error.is_none());
        let result: wire::InputResult = decode_service_message(&response.payload).unwrap();
        assert_eq!(result.consumed, expected);
    }
}

#[test]
fn subscriptions_cancel_on_reapply_empty_clear_and_checkpoint_without_events() {
    use std::sync::atomic::Ordering;
    let shared = SharedState::default();
    let bus = std::sync::Arc::new(bmux_plugin::EventBus::new());
    shared.set_events(Some(std::sync::Arc::clone(&bus)));
    let kind = bmux_plugin_sdk::PluginEventKind::from_owned(format!(
        "test/view-cancel-{}",
        shared.runtime.hook_scope
    ));
    let sender = bus.register_channel::<String>(kind.clone());
    let access = crate::decoration_state::ScriptAccessSpec {
        state_channels: vec![],
        event_channels: vec![kind.as_str().into()],
        services: vec![],
    };
    let wait = || {
        bmux_test_support::wait::until("obsolete subscriptions to end", || {
            shared.runtime.active_subscriptions.load(Ordering::SeqCst) == 0
        });
    };
    for generation in 1..=12 {
        let access = access.clone();
        let shared_for_install = shared.clone();
        shared.with_state(move |state| {
            state.script_subscription_generation = generation;
            crate::install_script_event_subscriptions(
                &shared_for_install,
                state,
                Some(access),
                generation,
            );
        });
        crate::apply_theme_extension_toml(&shared, "", &[], &crate::ScriptHostAccess::default())
            .unwrap();
        wait();
        assert_eq!(sender.receiver_count(), 0);
    }
    let access = access.clone();
    let shared_for_install = shared.clone();
    shared.with_state(move |state| {
        state.script_subscription_generation = 100;
        crate::install_script_event_subscriptions(&shared_for_install, state, Some(access), 100);
    });
    send_engine_command_blocking(&shared, |reply| DecorationEngineCommand::ScriptCheckpoint {
        restore: false,
        reply,
    })
    .unwrap()
    .unwrap();
    wait();
    assert_eq!(sender.receiver_count(), 0);
}

/// `apply-view-theme-extension-for`: the theme coordinator themes a client's
/// view without a call from that client, and only one that exists.
#[test]
fn only_the_theme_themes_a_clients_view_for_it() {
    let plugin = DecorationPlugin::new();
    let (views, state) = (&plugin.views, &plugin.state);
    let (watching, unknown) = (id(911), id(912));
    let _ = call(
        &plugin,
        watching,
        "decoration-view-v1",
        "update-layout",
        &layout(id(913), id(914), 20, 1),
    );
    let apply = |caller, client| {
        views.apply_theme_for_client(
            caller,
            client,
            state,
            commands::ApplyViewThemeExtensionRequest {
                toml: "[focused]\nstyle = 'thick'\nfg = '#ff0000'".into(),
                config_dir_candidates: Vec::new(),
            },
            &crate::ScriptHostAccess::default(),
        )
    };
    assert!(apply(Some("example.other"), watching).is_err());
    assert!(apply(None, watching).is_err());
    assert!(apply(Some("bmux.theme"), unknown).is_err());
    assert!(views.entries.lock().unwrap().get(&unknown).is_none());
    assert_eq!(apply(Some("bmux.theme"), watching), Ok(Ok(())));
    let shown = views.entries.lock().unwrap()[&watching]
        .lock()
        .unwrap()
        .state
        .read_model(|model| model.current_theme.clone());
    assert_eq!(shown.expect("theme").focused.style, "thick");
}

/// `restore-view-script-state-for`: the theme coordinator restores a
/// client's checkpoint it made, without a call from that client; every other
/// case is refused and leaves the checkpoint in place.
#[test]
fn only_the_theme_restores_a_clients_theme_checkpoint_for_it() {
    let plugin = DecorationPlugin::new();
    let (views, state) = (&plugin.views, &plugin.state);
    let previewing = id(901);
    let other = id(902);
    let unknown = id(903);
    for client in [previewing, other] {
        let _ = call(
            &plugin,
            client,
            "decoration-view-v1",
            "update-layout",
            &layout(id(904), id(905), 20, 1),
        );
    }
    views
        .checkpoint_for(
            Some(previewing),
            Some("bmux.theme"),
            state,
            ViewCheckpoint::Checkpoint,
        )
        .unwrap()
        .unwrap();
    // Another plugin may not restore it.
    assert!(
        views
            .restore_for_client(Some("example.other"), previewing, state)
            .is_err()
    );
    assert!(views.restore_for_client(None, previewing, state).is_err());
    // A client without a view, or without a checkpoint, has nothing to restore.
    assert!(
        views
            .restore_for_client(Some("bmux.theme"), unknown, state)
            .is_err()
    );
    assert!(views.entries.lock().unwrap().get(&unknown).is_none());
    assert!(
        views
            .restore_for_client(Some("bmux.theme"), other, state)
            .is_err()
    );
    // A checkpoint the theme did not make (the view's engine checkpointed
    // directly) is not the theme's to restore.
    let other_state = views.entries.lock().unwrap()[&other]
        .lock()
        .unwrap()
        .state
        .clone();
    send_engine_command_blocking(&other_state, |reply| {
        DecorationEngineCommand::ScriptCheckpoint {
            restore: false,
            reply,
        }
    })
    .unwrap()
    .unwrap();
    assert!(
        views
            .restore_for_client(Some("bmux.theme"), other, state)
            .is_err()
    );
    // The theme's own checkpoint for the previewing client: restored once.
    assert_eq!(
        views.restore_for_client(Some("bmux.theme"), previewing, state),
        Ok(Ok(()))
    );
    assert!(
        views
            .restore_for_client(Some("bmux.theme"), previewing, state)
            .is_err()
    );
}
