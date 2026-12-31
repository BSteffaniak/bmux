use super::*;
use crate::tests::{block, host};
use bmux_plugin::test_support::{TestServiceRouter, install_test_service_router};
use bmux_plugin_sdk::{NativeServiceContext, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message};

type Preferences = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

#[allow(clippy::result_large_err)] // TestServiceRouter fixes this external error type.
fn router(preferences: &Preferences, writes: &Arc<Mutex<usize>>) -> TestServiceRouter {
    let preferences = Arc::clone(preferences);
    let writes = Arc::clone(writes);
    crate::tests::checked_test_router(Arc::new(
        move |_, _, capability, _, _, operation, payload| match (capability, operation) {
            ("bmux.storage", "get") => {
                let request: bmux_plugin_sdk::StorageGetRequest = decode_service_message(&payload)?;
                encode_service_message(&bmux_plugin_sdk::StorageGetResponse {
                    value: preferences
                        .lock()
                        .expect("preferences")
                        .get(request.key.as_str())
                        .cloned(),
                })
            }
            ("bmux.storage", "set") => {
                let request: bmux_plugin_sdk::StorageSetRequest = decode_service_message(&payload)?;
                preferences
                    .lock()
                    .expect("preferences")
                    .insert(request.key.as_str().into(), request.value);
                *writes.lock().expect("writes") += 1;
                encode_service_message(&())
            }
            (
                "bmux.decoration.write",
                "apply-view-theme-extension" | "apply-view-theme-extension-for",
            ) => encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(())),
            (
                "bmux.decoration.write",
                "checkpoint-view-script-state"
                | "restore-view-script-state"
                | "restore-view-script-state-for"
                | "discard-view-script-checkpoint",
            ) => encode_service_message(&Ok::<(), String>(())),
            _ => panic!("unexpected {capability}/{operation}"),
        },
    ))
}

fn context(owner: u8) -> NativeServiceContext {
    let mut context = crate::tests::service_context(Some(
        bmux_toml::from_str("theme = 'minimal'").expect("settings"),
    ));
    context.caller_client_id = Some(
        format!("00000000-0000-0000-0000-{owner:012}")
            .parse()
            .expect("uuid"),
    );
    context
}

fn invoke<T: serde::Serialize, R: serde::de::DeserializeOwned>(
    plugin: &ThemePlugin,
    context: &NativeServiceContext,
    interface: &str,
    operation: &str,
    request: &T,
) -> R {
    let mut context = context.clone();
    context.request.service.interface_id = interface.into();
    context.request.operation = operation.into();
    context.request.payload = encode_service_message(request).expect("request");
    let response = block(serve(plugin, context));
    assert!(response.error.is_none(), "{:?}", response.error);
    decode_service_message(&response.payload).expect("response")
}

/// Serve one invocation through the generated dispatch of the interface it
/// names, as the host does for an activation handed `context`'s settings and
/// connection roots.
async fn serve(plugin: &ThemePlugin, context: NativeServiceContext) -> ServiceResponse {
    plugin.bind_roots_for_test(context.settings.clone(), context.connection.clone());
    // The call's host services end with the call, as the host's do.
    let open = Arc::new(switchy_thread::sync::atomic::AtomicBool::new(true));
    let services = crate::tests::routed_services_while(
        bmux_plugin::test_support::test_service_router(),
        Some(Arc::clone(&open)),
    );
    let call = Call::from_service(
        bmux_plugin_sdk::PluginCallContext {
            callback_execution: None,
            invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
            cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
            host_services: Some(services),
        },
        &context,
    );
    let result = if context.request.service.interface_id == "theme-state" {
        control_contract::theme_state::v1::dispatch(plugin, call, context).await
    } else if context.request.service.interface_id == "appearance-v1" {
        control_contract::appearance_v1::v1::dispatch(plugin, call, context).await
    } else if context.request.service.interface_id == "appearance-v2" {
        control_contract::appearance_v2::v1::dispatch(plugin, call, context).await
    } else if context.request.service.interface_id == "appearance-v3" {
        control_contract::appearance_v3::v1::dispatch(plugin, call, context).await
    } else {
        control_contract::theme_control_v1::v1::dispatch(plugin, call, context).await
    };
    open.store(false, std::sync::atomic::Ordering::Release);
    result.unwrap_or_else(|error| author::error_response(&error))
}

fn current(
    plugin: &ThemePlugin,
    context: &NativeServiceContext,
) -> control_contract::theme_control_v1::Snapshot {
    invoke(plugin, context, "theme-control-v1", "current", &())
}

fn select(
    plugin: &ThemePlugin,
    context: &NativeServiceContext,
    revision: u64,
    name: &str,
) -> control_contract::theme_control_v1::Snapshot {
    let result: Result<control_contract::theme_control_v1::Snapshot, String> = invoke(
        plugin,
        context,
        "theme-control-v1",
        "select",
        &control_contract::theme_control_v1::client::SelectRequest {
            expected_revision: revision,
            selection: ThemeSelection::Preset { name: name.into() },
        },
    );
    result.expect("selection")
}

#[test]
fn owners_preview_cancel_and_close_are_isolated() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let plugin = ThemePlugin::default();
    let a = context(1);
    let b = context(2);
    current(&plugin, &a);
    current(&plugin, &b);
    select(&plugin, &a, 0, "hacker");
    select(&plugin, &b, 0, "minimal");
    let av = plugin.view(&host(&a)).expect("a");
    let bv = plugin.view(&host(&b)).expect("b");
    let at = block(av.state.begin_preview(&host(&a), 1)).expect("a preview");
    let bt = block(bv.state.begin_preview(&host(&b), 1)).expect("b preview");
    assert_ne!(at, bt);
    block(av.state.preview_theme(
        &host(&a),
        at,
        &ThemeSelection::Preset {
            name: "minimal".into(),
        },
    ))
    .expect("preview");
    block(bv.state.preview_theme(
        &host(&b),
        bt,
        &ThemeSelection::Preset {
            name: "hacker".into(),
        },
    ))
    .expect("preview");
    assert!(block(bv.state.cancel_preview(&host(&b), at)).is_err());
    block(av.state.cancel_preview(&host(&a), at)).expect("cancel");
    assert_eq!(
        block(av.effective())
            .expect("a effective")
            .appearance
            .foreground,
        "#39ff14"
    );
    av.close();
    assert!(av.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(!bv.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(bv.state.preview.try_lock().expect("b preview").is_some());
    block(bv.state.cancel_preview(&host(&b), bt)).expect("cancel b");
    assert_eq!(current(&plugin, &b).revision, 1);
    assert_eq!(*writes.lock().expect("writes"), 0);
}

#[test]
fn explicit_default_overrides_legacy_policy_only_for_new_and_reset_views() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let plugin = ThemePlugin::default();
    let a = context(1);
    current(&plugin, &a);
    select(&plugin, &a, 0, "minimal");
    let default = default_snapshot(&plugin.default, &host(&a)).expect("default");
    assert_eq!(default.selection, ThemeSelection::Configured);
    select_default(
        &plugin.default,
        &host(&a),
        0,
        ThemeSelection::Preset {
            name: "hacker".into(),
        },
    )
    .expect("save default");
    assert_eq!(
        current(&plugin, &a).selection,
        ThemeSelection::Preset {
            name: "minimal".into()
        }
    );
    assert_eq!(
        current(&plugin, &context(2)).selection,
        default_snapshot(&plugin.default, &host(&a))
            .expect("default")
            .selection
    );
    let reset: Result<control_contract::theme_control_v1::Snapshot, String> = invoke(
        &plugin,
        &a,
        "theme-control-v1",
        "reset-view",
        &control_contract::theme_control_v1::client::ResetViewRequest {
            expected_revision: 1,
        },
    );
    assert_eq!(
        reset.expect("reset").selection,
        ThemeSelection::Preset {
            name: "hacker".into()
        }
    );
    assert_eq!(*writes.lock().expect("writes"), 1);
    // Durable explicit defaults survive a fresh owner even under declared_on_connect.
    assert_eq!(
        current(&ThemePlugin::default(), &context(3)).selection,
        ThemeSelection::Preset {
            name: "hacker".into()
        }
    );
}

#[test]
fn reset_preserves_configured_split_composition() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let plugin = ThemePlugin::default();
    let mut a = context(1);
    a.settings = Some(
        bmux_toml::from_str("appearance_themes=['hacker']\ncomponent_themes=['pulse-border']")
            .expect("settings"),
    );
    current(&plugin, &a);
    let expected = block(plugin.view(&host(&a)).expect("view").effective()).expect("baseline");
    select(&plugin, &a, 0, "minimal");
    let reset: Result<control_contract::theme_control_v1::Snapshot, String> = invoke(
        &plugin,
        &a,
        "theme-control-v1",
        "reset-view",
        &control_contract::theme_control_v1::client::ResetViewRequest {
            expected_revision: 1,
        },
    );
    assert_eq!(reset.expect("reset").selection, ThemeSelection::Configured);
    let actual = block(plugin.view(&host(&a)).expect("view").effective()).expect("effective");
    assert_eq!(actual.appearance, expected.appearance);
    assert_eq!(actual.plugins, expected.plugins);
    assert_eq!(*writes.lock().expect("writes"), 0);
}

/// The settings of the plugin change while two attachments use it.
#[test]
fn views_follow_changed_settings() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let plugin = ThemePlugin::default();
    let (mut a, mut b) = (context(1), context(2));
    let foreground = |plugin: &ThemePlugin, context: &NativeServiceContext| {
        let appearance: Appearance =
            invoke(plugin, context, "theme-state", "active-appearance", &());
        appearance.foreground
    };
    let minimal = foreground(&plugin, &a);
    assert_eq!(foreground(&plugin, &b), minimal);
    // One picked a theme of its own.
    let picked = current(&plugin, &b);
    select(&plugin, &b, picked.revision, "default");
    let own = foreground(&plugin, &b);
    assert_ne!(own, minimal);

    let mut change = |text: &str| {
        let settings = Some(bmux_toml::from_str::<bmux_toml::Value>(text).expect("settings"));
        let taken = block(plugin.settings_changed(settings.clone()));
        if taken.is_ok() {
            a.settings.clone_from(&settings);
            b.settings.clone_from(&settings);
        }
        (
            taken.is_ok(),
            foreground(&plugin, &a),
            foreground(&plugin, &b),
        )
    };
    // Settings that are no settings change nothing.
    assert_eq!(change("theme = 5"), (false, minimal.clone(), own.clone()));
    // Neither does a theme that is not there, which the plugin refuses.
    let mut typo = context(3);
    typo.settings = Some(bmux_toml::from_str("theme = 'hakcer'").expect("settings"));
    let error = super::check_theme(&host(&typo)).expect_err("there is no such theme");
    assert!(error.contains("hakcer"), "{error}");
    typo.settings = Some(bmux_toml::from_str("theme = 'hacker'").expect("settings"));
    assert_eq!(super::check_theme(&host(&typo)), Ok(()));
    // Another setting keeps what the user picked.
    let other = change("theme = 'minimal'\npersistence = 'declared_on_connect'");
    assert_eq!(other, (true, minimal, own));
    // Another theme in the configuration is one more choice, and the last one counts.
    let (_, first, second) = change("theme = 'hacker'");
    assert_eq!(first, second);
    assert_ne!((true, first, second), other);
}

#[test]
fn scope_tracks_latest_baseline_beneath_selection_and_preview() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let root = std::env::temp_dir().join(format!("bmux-theme-scope-{}", std::process::id()));
    let a_dir = root.join("a");
    let b_dir = root.join("b");
    switchy_fs::sync::create_dir_all(&a_dir).expect("a");
    switchy_fs::sync::create_dir_all(&b_dir).expect("b");
    switchy_fs::sync::write(root.join("bmux.toml"), "").expect("global");
    switchy_fs::sync::write(
        a_dir.join("bmux.toml"),
        "[plugins.settings.\"bmux.theme\"]\ntheme='hacker'\n",
    )
    .expect("a config");
    switchy_fs::sync::write(
        b_dir.join("bmux.toml"),
        "[plugins.settings.\"bmux.theme\"]\ntheme='tetris'\n",
    )
    .expect("b config");
    let plugin = ThemePlugin::default();
    let mut c = context(4);
    c.connection.config_dir = root.to_string_lossy().into_owned();
    c.connection.config_dir_candidates = vec![c.connection.config_dir.clone()];
    let _: control_contract::theme_state::Appearance =
        invoke(&plugin, &c, "theme-state", "active-appearance", &());
    let cwd_query = |path: &std::path::Path| -> control_contract::theme_state::Appearance {
        invoke(
            &plugin,
            &c,
            "theme-state",
            "active-appearance-for-cwd",
            &control_contract::theme_state::client::ActiveAppearanceForCwdRequest {
                cwd: path.to_string_lossy().into_owned(),
            },
        )
    };
    assert_eq!(cwd_query(&a_dir).foreground, "#39ff14");
    assert_eq!(cwd_query(&b_dir).foreground, "#d8e8ff");
    assert_eq!(cwd_query(&a_dir).foreground, "#39ff14");
    select(&plugin, &c, 0, "minimal");
    let selected = cwd_query(&a_dir);
    assert_eq!(cwd_query(&b_dir), selected);
    let reset: Result<control_contract::theme_control_v1::Snapshot, String> = invoke(
        &plugin,
        &c,
        "theme-control-v1",
        "reset-view",
        &control_contract::theme_control_v1::client::ResetViewRequest {
            expected_revision: 1,
        },
    );
    assert_eq!(reset.expect("reset").selection, ThemeSelection::Configured);
    assert_eq!(cwd_query(&b_dir).foreground, "#d8e8ff");
    let v = plugin.view(&host(&c)).expect("view");
    let token = block(v.state.begin_preview(&host(&c), 2)).expect("preview");
    block(v.state.preview_theme(
        &host(&c),
        token,
        &ThemeSelection::Preset {
            name: "minimal".into(),
        },
    ))
    .expect("preview");
    cwd_query(&a_dir);
    assert!(v.state.preview.try_lock().expect("preview").is_some());
    block(v.state.cancel_preview(&host(&c), token)).expect("cancel");
    let reset: Result<control_contract::theme_control_v1::Snapshot, String> = invoke(
        &plugin,
        &c,
        "theme-control-v1",
        "reset-view",
        &control_contract::theme_control_v1::client::ResetViewRequest {
            expected_revision: 2,
        },
    );
    reset.expect("reset preview baseline");
    assert_eq!(cwd_query(&a_dir).foreground, "#39ff14");
    switchy_fs::sync::remove_dir_all(root).expect("cleanup owned test directory");
}

#[derive(Default)]
struct Capture {
    values: Mutex<BTreeMap<switchy_uuid::Uuid, Vec<u8>>>,
    publishes: std::sync::atomic::AtomicUsize,
    liveness: Mutex<BTreeMap<switchy_uuid::Uuid, bool>>,
    /// The shaders kept for each client.
    shaders: Mutex<BTreeMap<switchy_uuid::Uuid, Vec<u8>>>,
    /// The stack chosen for each client.
    chosen: Mutex<BTreeMap<switchy_uuid::Uuid, Vec<u8>>>,
}
impl bmux_plugin_sdk::WireEventSink for Capture {
    fn is_connected(&self, recipient: switchy_uuid::Uuid) -> Option<bool> {
        self.liveness
            .lock()
            .expect("liveness")
            .get(&recipient)
            .copied()
    }
    fn publish(&self, _event: bmux_ipc::Event) -> Result<(), bmux_plugin_sdk::WireEventSinkError> {
        panic!("personal appearance must never broadcast")
    }
    fn publish_retained_to(
        &self,
        recipient: switchy_uuid::Uuid,
        kind: String,
        payload: Vec<u8>,
    ) -> Result<(), bmux_plugin_sdk::WireEventSinkError> {
        if kind == bmux_shaders_plugin_api::shaders_theme_v1::STATE_KIND.as_str() {
            self.shaders
                .lock()
                .expect("shaders")
                .insert(recipient, payload);
            return Ok(());
        }
        if kind == bmux_shaders_plugin_api::shaders_chosen_v1::STATE_KIND.as_str() {
            self.chosen
                .lock()
                .expect("chosen")
                .insert(recipient, payload);
            return Ok(());
        }
        assert_eq!(kind, crate::RUNTIME_APPEARANCE_STATE_KIND.as_str());
        self.values
            .lock()
            .expect("values")
            .insert(recipient, payload);
        self.publishes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn clear_retained_to(
        &self,
        recipient: switchy_uuid::Uuid,
        kind: &str,
    ) -> Result<(), bmux_plugin_sdk::WireEventSinkError> {
        if kind == bmux_shaders_plugin_api::shaders_chosen_v1::STATE_KIND.as_str() {
            self.chosen.lock().expect("chosen").remove(&recipient);
            return Ok(());
        }
        if kind == bmux_shaders_plugin_api::shaders_theme_v1::STATE_KIND.as_str() {
            self.shaders.lock().expect("shaders").remove(&recipient);
            return Ok(());
        }
        self.values.lock().expect("values").remove(&recipient);
        Ok(())
    }
}

#[test]
fn explicit_runtime_sink_does_not_cross_frontends() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let first_sink = Arc::new(Capture::default());
    let second_sink = Arc::new(Capture::default());
    let first =
        ThemePlugin::with_runtime(Arc::new(bmux_plugin::EventBus::new()), first_sink.clone());
    let second =
        ThemePlugin::with_runtime(Arc::new(bmux_plugin::EventBus::new()), second_sink.clone());
    let a = context(81);
    let b = context(82);
    let _: control_contract::theme_state::Appearance =
        invoke(&first, &a, "theme-state", "active-appearance", &());
    assert!(
        first_sink
            .values
            .lock()
            .unwrap()
            .contains_key(&a.caller_client_id.unwrap())
    );
    assert!(second_sink.values.lock().unwrap().is_empty());
    let _: control_contract::theme_state::Appearance =
        invoke(&second, &b, "theme-state", "active-appearance", &());
    assert!(
        !second_sink
            .values
            .lock()
            .unwrap()
            .contains_key(&a.caller_client_id.unwrap())
    );
    drop(first);
    assert!(first_sink.values.lock().unwrap().is_empty());
    assert!(
        second_sink
            .values
            .lock()
            .unwrap()
            .contains_key(&b.caller_client_id.unwrap())
    );
}

#[test]
fn a_theme_with_shaders_sends_them_to_its_own_client_and_takes_them_back() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let capture = Arc::new(Capture::default());
    let plugin = ThemePlugin::with_runtime(Arc::new(bmux_plugin::EventBus::new()), capture.clone());
    let (a, b) = (context(91), context(92));
    let of = |context: &NativeServiceContext| {
        capture
            .shaders
            .lock()
            .expect("shaders")
            .get(&context.caller_client_id.expect("caller"))
            .map(|bytes| serde_json::from_slice::<ThemeShaders>(bytes).expect("shaders"))
    };
    current(&plugin, &b);
    select(&plugin, &a, 0, "hacker");
    assert_eq!(of(&a), None, "a theme without shaders sends nothing");
    select(&plugin, &a, 1, "retro");
    let sent = of(&a).expect("retro asks for shaders");
    assert_eq!(sent.stack[0].shader, "crt");
    assert_eq!(of(&b), None);
    select(&plugin, &a, 2, "hacker");
    assert_eq!(of(&a), Some(ThemeShaders::default()));
    select(&plugin, &a, 3, "retro");
    drop(plugin);
    assert_eq!(of(&a), None);
}

#[test]
fn publication_is_private_cached_and_close_cannot_reretain() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let _router = install_test_service_router(router(&preferences, &writes));
    let capture = Arc::new(Capture::default());
    let events = Arc::new(bmux_plugin::EventBus::new());
    let sentinel = crate::RuntimeAppearance {
        foreground: "#123456".into(),
        ..crate::RuntimeAppearance::default()
    };
    let appearance_sender = events.register_state_channel::<crate::RuntimeAppearance>(
        crate::RUNTIME_APPEARANCE_STATE_KIND,
        sentinel.clone(),
    );
    appearance_sender.send_replace(Arc::new(sentinel.clone()));
    drop(appearance_sender);
    let plugin = ThemePlugin::with_runtime(events.clone(), capture.clone());
    let a = context(5);
    current(&plugin, &a);
    let first = capture.publishes.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(first, 1, "initial hydration retained once");
    for _ in 0..10 {
        let _: control_contract::theme_state::Appearance =
            invoke(&plugin, &a, "theme-state", "active-appearance", &());
        current(&plugin, &a);
    }
    assert_eq!(
        capture.publishes.load(std::sync::atomic::Ordering::Relaxed),
        first
    );
    select(&plugin, &a, 0, "hacker");
    assert_eq!(
        capture.publishes.load(std::sync::atomic::Ordering::Relaxed),
        first + 1
    );
    let global = events
        .subscribe_state::<crate::RuntimeAppearance>(&crate::RUNTIME_APPEARANCE_STATE_KIND)
        .expect("global")
        .0;
    assert_eq!(*global, sentinel);
    let view = plugin.view(&host(&a)).expect("view");
    std::thread::scope(|scope| {
        // A delivery in flight holds the publication lock; close waits for it.
        let delivering = view.published.lock().expect("published");
        let closing = Arc::clone(&view);
        let close = scope.spawn(move || closing.close());
        drop(delivering);
        close.join().expect("close");
    });
    block(view.publish());
    assert!(
        !capture
            .values
            .lock()
            .expect("values")
            .contains_key(&a.caller_client_id.expect("caller"))
    );
    drop(plugin);
}

#[test]
fn neutral_liveness_retires_without_clients_plugin_and_preserves_unknown() {
    // No clients service/event provider or test router is installed. The sink is
    // the transport authority; an unsupported/no-op observation is not death.
    let plugin = ThemePlugin::default();
    let a = context(7);
    let b = context(8);
    let c = context(9);
    let av = plugin.view(&host(&a)).expect("a");
    let bv = plugin.view(&host(&b)).expect("b");
    let cv = plugin.view(&host(&c)).expect("c");
    let capture = Capture::default();
    capture.liveness.lock().expect("liveness").extend([
        (a.caller_client_id.expect("a"), false),
        (b.caller_client_id.expect("b"), true),
    ]);
    assert!(retire_disconnected(&plugin.views, &bmux_plugin_sdk::NoopWireEventSink).is_empty());
    let retired = retire_disconnected(&plugin.views, &capture);
    assert_eq!(retired.len(), 1);
    assert!(Arc::ptr_eq(&retired[0], &av));
    // Retirement returns handles for close outside the global registry lock.
    assert!(plugin.views.try_lock().is_ok());
    for view in retired {
        view.close();
    }
    assert!(av.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(!bv.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(!cv.closed.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(plugin.views.lock().expect("views").len(), 2);
    capture
        .liveness
        .lock()
        .expect("liveness")
        .insert(c.caller_client_id.expect("c"), false);
    let retired = retire_disconnected(&plugin.views, &capture);
    assert_eq!(retired.len(), 1);
    assert!(Arc::ptr_eq(&retired[0], &cv));
    for view in retired {
        view.close();
    }
    assert_eq!(plugin.views.lock().expect("views").len(), 1);
}

/// A preview whose opening call has returned (its host services ended with
/// it) still restores when it expires: the owner's next call restores it
/// through that call's own services, and the view keeps no recovery debt.
#[test]
fn an_expired_preview_restores_after_its_opening_call_returned() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let restores = Arc::new(Mutex::new(0_usize));
    let counted = Arc::clone(&restores);
    let base = router(&preferences, &writes);
    let _router = install_test_service_router(Arc::new(
        #[allow(clippy::result_large_err)] // TestServiceRouter fixes this external error type.
        move |plugin, caller, capability, kind, interface, operation, payload| {
            if operation == "restore-view-script-state" {
                *counted.lock().expect("restores") += 1;
            }
            base(
                plugin, caller, capability, kind, interface, operation, payload,
            )
        },
    ));
    let plugin = ThemePlugin::default();
    let a = context(1);
    let revision = current(&plugin, &a).revision;
    let token: Result<u64, String> = invoke(
        &plugin,
        &a,
        "theme-control-v1",
        "begin-preview",
        &control_contract::theme_control_v1::client::BeginPreviewRequest {
            expected_revision: revision,
        },
    );
    token.expect("preview begins");
    let view = plugin.view(&host(&a)).expect("view");
    block(async {
        view.state
            .preview
            .lock()
            .await
            .as_mut()
            .expect("active preview")
            .expires_at = switchy_time::Instant::now();
    });
    assert_eq!(*restores.lock().expect("restores"), 0);

    current(&plugin, &a);

    assert_eq!(*restores.lock().expect("restores"), 1);
    assert!(view.state.preview.try_lock().expect("preview").is_none());
    assert!(
        !view
            .state
            .recovery_required
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

/// The clients plugin's word on who is attached.
fn attached(
    clients: &[u128],
) -> switchy_async::sync::watch::Receiver<Arc<clients_watching_v1::Watching>> {
    switchy_async::sync::watch::channel(Arc::new(Watching {
        watched: Vec::new(),
        unwatched: clients
            .iter()
            .map(|client| switchy_uuid::Uuid::from_u128(*client))
            .collect(),
    }))
    .1
}

/// The detach watcher runs by the clock only while time can tell it something.
#[test]
fn views_of_attached_clients_need_no_clock() {
    let preferences = Preferences::default();
    let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
    let plugin = ThemePlugin::default();
    assert!(!block(needs_watching(&plugin.views, None)), "no view");
    plugin.view(&host(&context(1))).expect("view");
    assert!(!block(needs_watching(&plugin.views, Some(&attached(&[1])))));
    assert!(
        block(needs_watching(&plugin.views, Some(&attached(&[2])))),
        "its client detached and may still be connected"
    );
    assert!(
        block(needs_watching(&plugin.views, None)),
        "nobody tells who is attached"
    );
}

/// The running watcher, asleep while its client is attached, retires the view
/// when the client is gone, without a second's wait once that is announced.
#[test]
fn a_sleeping_watcher_retires_a_view_whose_client_left() {
    let client = switchy_uuid::Uuid::from_u128(1);
    let bus = Arc::new(bmux_plugin::EventBus::new());
    let watching = |clients: &[switchy_uuid::Uuid]| Watching {
        watched: clients.to_vec(),
        unwatched: Vec::new(),
    };
    bus.register_state_channel(clients_watching_v1::STATE_KIND, watching(&[client]));
    let sink = Arc::new(Capture::default());
    sink.liveness.lock().expect("liveness").insert(client, true);
    let plugin = ThemePlugin::with_runtime(Arc::clone(&bus), sink.clone());
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        plugin.watch_detach();
        plugin.view(&host(&context(1))).expect("view");
        switchy_async::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(plugin.views.lock().expect("views").len(), 1);

        sink.liveness
            .lock()
            .expect("liveness")
            .insert(client, false);
        bus.publish_state(&clients_watching_v1::STATE_KIND, watching(&[]))
            .expect("who is attached is published");
        let retired = async {
            while !plugin.views.lock().expect("views").is_empty() {
                switchy_async::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        };
        switchy_async::time::timeout(std::time::Duration::from_secs(30), retired)
            .await
            .expect("the view is retired");
    });
}

/// A preview whose owner stopped renewing it (its attachment is stuck and
/// makes no theme call) reverts on the server: the expiry restores the
/// owner's checkpoint through the activation's own services, naming the
/// owner, and clears the preview without leaving recovery debt.
#[test]
fn an_expired_preview_with_no_owner_call_is_restored() {
    let preferences = Preferences::default();
    let writes = Arc::new(Mutex::new(0));
    let restored_for = Arc::new(Mutex::new(Vec::<switchy_uuid::Uuid>::new()));
    let observed = Arc::clone(&restored_for);
    let base = router(&preferences, &writes);
    // Checked like every routed call: the request arrives decoded.
    let recovery_router = crate::tests::checked_test_router(Arc::new(
        #[allow(clippy::result_large_err)] // TestServiceRouter fixes this external error type.
        move |_, _, _, _, _, _, payload| {
            let request: bmux_decoration_plugin_api::decoration_checkpoint_recovery::client::RestoreViewScriptStateForRequest =
                decode_service_message(&payload)?;
            observed.lock().expect("restores").push(request.client_id);
            encode_service_message(&Ok::<(), String>(()))
        },
    ));
    let _router = install_test_service_router(Arc::new(
        #[allow(clippy::result_large_err)] // TestServiceRouter fixes this external error type.
        move |plugin, caller, capability, kind, interface, operation, payload| {
            if operation == "restore-view-script-state-for" {
                return recovery_router(
                    plugin, caller, capability, kind, interface, operation, payload,
                );
            }
            base(
                plugin, caller, capability, kind, interface, operation, payload,
            )
        },
    ));
    let plugin = ThemePlugin::default();
    let a = context(1);
    let revision = current(&plugin, &a).revision;
    let token: Result<u64, String> = invoke(
        &plugin,
        &a,
        "theme-control-v1",
        "begin-preview",
        &control_contract::theme_control_v1::client::BeginPreviewRequest {
            expected_revision: revision,
        },
    );
    token.expect("preview begins");
    let view = plugin.view(&host(&a)).expect("view");
    // While a preview is open, the watcher looks by the clock.
    let attached = attached(&[1]);
    assert!(block(needs_watching(&plugin.views, Some(&attached))));
    // Not yet expired: nothing to restore.
    let activation = crate::tests::routed_services(None);
    block(expire_unattended_previews(&plugin.views, &activation));
    assert!(restored_for.lock().expect("restores").is_empty());
    block(async {
        view.state
            .preview
            .lock()
            .await
            .as_mut()
            .expect("active preview")
            .expires_at = switchy_time::Instant::now();
    });

    block(expire_unattended_previews(&plugin.views, &activation));

    assert_eq!(
        &*restored_for.lock().expect("restores"),
        &[a.caller_client_id.expect("owner")]
    );
    assert!(view.state.preview.try_lock().expect("preview").is_none());
    assert!(
        !view
            .state
            .recovery_required
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

mod looks {
    use super::*;
    use bmux_shaders_plugin_api::shaders_chosen_v1::{Choice, Chosen, ChosenShader};
    use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
    #[cfg(not(feature = "simulator"))]
    use control_contract::appearance_v1::client::{DeleteThemeRequest, SaveThemeRequest};
    use control_contract::appearance_v1::{Draft, LineChange};
    use control_contract::appearance_v2::client::{KeepRequest, ShowRequest};
    use control_contract::appearance_v2::{Changes, Gallery};
    use control_contract::appearance_v3 as v3;
    use control_contract::theme_control_v1::client::{BeginPreviewRequest, CancelPreviewRequest};

    fn preset(name: &str) -> ThemeSelection {
        ThemeSelection::Preset { name: name.into() }
    }

    fn thick() -> Changes {
        Changes {
            focused: LineChange {
                style: Some("thick".into()),
                ..LineChange::default()
            },
            ..Changes::default()
        }
    }

    fn begin(plugin: &ThemePlugin, context: &NativeServiceContext) -> u64 {
        let expected_revision = current(plugin, context).revision;
        let token: Result<u64, String> = invoke(
            plugin,
            context,
            "theme-control-v1",
            "begin-preview",
            &BeginPreviewRequest { expected_revision },
        );
        token.expect("preview")
    }

    fn show(
        plugin: &ThemePlugin,
        context: &NativeServiceContext,
        token: u64,
        (selection, changes): (ThemeSelection, Changes),
        draft: Option<Draft>,
    ) -> Result<(), String> {
        let request = ShowRequest {
            token,
            selection,
            changes,
            draft,
        };
        invoke(plugin, context, "appearance-v2", "show", &request)
    }

    fn keep(
        plugin: &ThemePlugin,
        context: &NativeServiceContext,
        (selection, changes): (ThemeSelection, Changes),
        window_only: bool,
    ) {
        let token = begin(plugin, context);
        let request = KeepRequest {
            token,
            selection,
            changes,
            window_only,
        };
        let kept: Result<Snapshot, String> =
            invoke(plugin, context, "appearance-v2", "keep", &request);
        kept.expect("kept");
    }

    fn gallery(plugin: &ThemePlugin, context: &NativeServiceContext) -> Gallery {
        let gallery: Result<Gallery, String> =
            invoke(plugin, context, "appearance-v2", "gallery", &());
        gallery.expect("gallery")
    }

    /// The foreground, and the style of the border with the focus.
    fn shown(plugin: &ThemePlugin, context: &NativeServiceContext) -> (String, String) {
        let view = plugin.view(&crate::tests::host(context)).expect("view");
        let theme = block(view.effective()).expect("theme");
        let style = theme
            .plugins
            .get("bmux.decoration")
            .and_then(|table| table.get("focused"))
            .and_then(|table| table.get("style"))
            .and_then(bmux_toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        (theme.appearance.foreground, style)
    }

    /// A plugin with an activation's own services, as a server has.
    fn activated() -> ThemePlugin {
        let plugin = ThemePlugin::default();
        *plugin.activation_host.write().expect("host") = Some(crate::tests::routed_services(
            bmux_plugin::test_support::test_service_router(),
        ));
        plugin
    }

    /// A theme's shaders come and go with the look it is shown in: also with one that is only
    /// tried, and with one whose window went away meanwhile.
    #[test]
    fn a_themes_shaders_follow_what_is_shown_kept_and_put_back() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let capture = Arc::new(Capture::default());
        let events = Arc::new(bmux_plugin::EventBus::new());
        let plugin = ThemePlugin::with_runtime(events, capture.clone());
        let a = context(94);
        let sent = || {
            let sent = capture.shaders.lock().expect("shaders");
            sent.get(&a.caller_client_id.expect("caller"))
                .map(|bytes| serde_json::from_slice::<ThemeShaders>(bytes).expect("shaders"))
                .map_or(0, |shaders| shaders.stack.len())
        };
        current(&plugin, &a);
        select(&plugin, &a, 0, "hacker");
        let retro = || (preset("retro"), thick());

        let token = begin(&plugin, &a);
        show(&plugin, &a, token, retro(), None).expect("shown");
        assert_eq!(sent(), 1, "shown");
        show(&plugin, &a, token, (preset("paper"), thick()), None).expect("shown");
        assert_eq!(sent(), 0, "the next theme has none");
        show(&plugin, &a, token, retro(), None).expect("shown");
        let cancelled: Result<(), String> = invoke(
            &plugin,
            &a,
            "theme-control-v1",
            "cancel-preview",
            &CancelPreviewRequest { token },
        );
        cancelled.expect("cancelled");
        assert_eq!(sent(), 0, "put back");

        // Nobody is there to put it back.
        let token = begin(&plugin, &a);
        show(&plugin, &a, token, retro(), None).expect("shown");
        assert_eq!(sent(), 1);
        let view = plugin.view(&host(&a)).expect("view");
        block(async {
            let mut preview = view.state.preview.lock().await;
            preview.as_mut().expect("preview").expires_at = switchy_time::Instant::now();
        });
        let services =
            crate::tests::routed_services(bmux_plugin::test_support::test_service_router());
        block(expire_unattended_previews(&plugin.views, &services));
        assert_eq!(sent(), 0, "put back once the preview ran out");

        keep(&plugin, &a, retro(), true);
        assert_eq!(sent(), 1, "kept");
    }

    /// One effect as the whole stack.
    fn stack(shader: &str) -> Chosen {
        Chosen {
            on: true,
            stack: vec![ChosenShader {
                shader: ThemeShader {
                    shader: shader.to_owned(),
                    ..ThemeShader::default()
                },
                enabled: true,
            }],
            chosen_at: 1,
        }
    }

    fn look_with(shader: &str) -> v3::Look {
        v3::Look {
            selection: preset("ember"),
            changes: Changes::default(),
            draft: None,
            effects: Some(stack(shader)),
        }
    }

    /// A theme plugin that has just started, with what it tells bterm's windows.
    fn started() -> (ThemePlugin, Arc<Capture>) {
        let capture = Arc::new(Capture::default());
        let events = Arc::new(bmux_plugin::EventBus::new());
        let plugin = ThemePlugin::with_runtime(events, capture.clone());
        *plugin.activation_host.write().expect("host") = Some(crate::tests::routed_services(
            bmux_plugin::test_support::test_service_router(),
        ));
        (plugin, capture)
    }

    /// The effects a window was told last.
    fn told(capture: &Capture, window: &NativeServiceContext) -> Option<Chosen> {
        let client = window.caller_client_id.expect("caller");
        let sent = capture.chosen.lock().expect("chosen").get(&client).cloned();
        let choice: Choice = serde_json::from_slice(&sent?).expect("choice");
        choice.chosen
    }

    fn try_effect(plugin: &ThemePlugin, window: &NativeServiceContext, shader: &str) -> u64 {
        let token = begin(plugin, window);
        let request = v3::client::ShowRequest {
            token,
            look: look_with(shader),
        };
        let shown: Result<(), String> = invoke(plugin, window, "appearance-v3", "show", &request);
        shown.expect("shown");
        token
    }

    fn keep_effect(
        plugin: &ThemePlugin,
        window: &NativeServiceContext,
        shader: &str,
        window_only: bool,
    ) {
        let request = v3::client::KeepRequest {
            token: begin(plugin, window),
            look: look_with(shader),
            window_only,
        };
        let kept: Result<Snapshot, String> =
            invoke(plugin, window, "appearance-v3", "keep", &request);
        kept.expect("kept");
    }

    /// Effects that are tried go again, with Esc and when the window is lost.
    #[test]
    fn effects_that_are_tried_are_put_back() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let (plugin, capture) = started();
        let (a, b) = (context(1), context(2));
        for window in [&a, &b] {
            current(&plugin, window);
        }
        let token = try_effect(&plugin, &a, "crt");
        assert_eq!(told(&capture, &a), Some(stack("crt")));
        assert_eq!(told(&capture, &b), None, "only where it is tried");
        let request = CancelPreviewRequest { token };
        let cancelled: Result<(), String> =
            invoke(&plugin, &a, "theme-control-v1", "cancel-preview", &request);
        cancelled.expect("cancelled");
        assert_eq!(told(&capture, &a), None, "put back");

        // Nobody is there to put it back.
        try_effect(&plugin, &a, "crt");
        let view = plugin.view(&host(&a)).expect("view");
        block(async {
            let mut preview = view.state.preview.lock().await;
            preview.as_mut().expect("preview").expires_at = switchy_time::Instant::now();
        });
        let services =
            crate::tests::routed_services(bmux_plugin::test_support::test_service_router());
        block(expire_unattended_previews(&plugin.views, &services));
        assert_eq!(told(&capture, &a), None, "the preview ran out");
    }

    /// Kept effects are part of the look: new windows have them, also after the server started
    /// again, and a panel that knows of none leaves them.
    #[test]
    fn kept_effects_are_there_for_new_windows() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let (plugin, capture) = started();
        let (a, b) = (context(1), context(2));
        for window in [&a, &b] {
            current(&plugin, window);
        }
        keep_effect(&plugin, &a, "bloom", false);
        for window in [&a, &b] {
            assert_eq!(
                told(&capture, window),
                Some(stack("bloom")),
                "all that follow"
            );
        }
        keep_effect(&plugin, &b, "vignette", true);
        assert_eq!(told(&capture, &b), Some(stack("vignette")));
        assert_eq!(told(&capture, &a), Some(stack("bloom")));
        // Older panels know no effects.
        keep(&plugin, &a, (preset("ember"), thick()), false);
        assert_eq!(told(&capture, &a), Some(stack("bloom")));

        // The server starts again.
        let (plugin, capture) = started();
        let new = context(3);
        current(&plugin, &new);
        assert_eq!(told(&capture, &new), Some(stack("bloom")));
        let window: Result<v3::Window, String> =
            invoke(&plugin, &new, "appearance-v3", "window", &());
        assert_eq!(window.expect("window").look.effects, Some(stack("bloom")));
    }

    #[test]
    fn a_look_kept_for_all_windows_reaches_those_that_follow() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let plugin = activated();
        let (a, b, own) = (context(1), context(2), context(3));
        for window in [&a, &b] {
            current(&plugin, window);
        }
        keep(&plugin, &own, (preset("paper"), Changes::default()), true);
        assert!(preferences.lock().expect("preferences").is_empty());
        let before = shown(&plugin, &own);

        keep(&plugin, &a, (preset("ember"), thick()), false);
        let ember = ("#eaddd3".to_owned(), "thick".to_owned());
        assert_eq!(shown(&plugin, &a), ember);
        assert_eq!(shown(&plugin, &b), ember, "without a call from that window");
        assert_eq!(shown(&plugin, &own), before, "it kept a look of its own");
        assert_eq!(current(&plugin, &b).selection, preset("ember"));
        // A window that attaches later starts with it.
        assert_eq!(
            shown(&plugin, &{
                let new = context(4);
                current(&plugin, &new);
                new
            }),
            ember
        );
        let all = gallery(&plugin, &b);
        assert_eq!(all.changes, thick());
        assert!(!all.window_only);
        let one = gallery(&plugin, &own);
        assert_eq!(one.changes, Changes::default());
        assert!(one.window_only);
    }

    /// A panel that does not know the switch of the panes' colors changes the borders only, and
    /// what was stored before there was one still counts.
    #[test]
    fn the_first_panel_leaves_the_panes_switch_alone() {
        use control_contract::appearance_v1::{BorderChanges, Window, client};
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let plugin = activated();
        let a = context(1);
        current(&plugin, &a);
        let panes = Changes {
            panes: Some(true),
            ..Changes::default()
        };
        keep(&plugin, &a, (preset("ember"), panes), false);
        let token = begin(&plugin, &a);
        let old: Result<Window, String> = invoke(&plugin, &a, "appearance-v1", "window", &());
        let BorderChanges {
            unfocused, zoomed, ..
        } = old.expect("window").changes;
        let request = client::KeepRequest {
            token,
            selection: preset("ember"),
            changes: BorderChanges {
                focused: thick().focused,
                unfocused,
                zoomed,
            },
            window_only: false,
        };
        let kept: Result<Snapshot, String> = invoke(&plugin, &a, "appearance-v1", "keep", &request);
        kept.expect("kept");
        let both = gallery(&plugin, &a).changes;
        assert_eq!(both.panes, Some(true));
        assert_eq!(both.focused, thick().focused);

        let stored = serde_json::to_value(thick()).expect("json");
        let mut before = stored.as_object().expect("record").clone();
        before.remove("panes");
        let read: Changes = serde_json::from_value(before.into()).expect("without the switch");
        assert_eq!(read, thick());
    }

    #[test]
    fn cancelling_restores_the_theme_and_the_borders() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let plugin = activated();
        let a = context(1);
        current(&plugin, &a);
        let before = shown(&plugin, &a);
        let token = begin(&plugin, &a);
        show(&plugin, &a, token, (preset("aurora"), thick()), None).expect("shown");
        assert_ne!(shown(&plugin, &a), before);
        let refused = LineChange {
            color: Some("red".into()),
            ..LineChange::default()
        };
        let refused = Changes {
            zoomed: refused,
            ..Changes::default()
        };
        show(&plugin, &a, token, (preset("aurora"), refused), None).expect_err("not a color");
        let cancelled: Result<(), String> = invoke(
            &plugin,
            &a,
            "theme-control-v1",
            "cancel-preview",
            &CancelPreviewRequest { token },
        );
        cancelled.expect("cancelled");
        assert_eq!(shown(&plugin, &a), before);
        assert!(preferences.lock().expect("preferences").is_empty());
    }

    #[test]
    fn a_window_trying_a_look_takes_the_chosen_one_afterwards() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let plugin = activated();
        let (a, b) = (context(1), context(2));
        for window in [&a, &b] {
            current(&plugin, window);
        }
        let token = begin(&plugin, &b);
        show(
            &plugin,
            &b,
            token,
            (preset("moss"), Changes::default()),
            None,
        )
        .expect("shown");
        let trying = shown(&plugin, &b);
        keep(&plugin, &a, (preset("dune"), Changes::default()), false);
        assert_eq!(shown(&plugin, &b), trying);
        let cancelled: Result<(), String> = invoke(
            &plugin,
            &b,
            "theme-control-v1",
            "cancel-preview",
            &CancelPreviewRequest { token },
        );
        cancelled.expect("cancelled");
        assert_eq!(shown(&plugin, &b), shown(&plugin, &a));
    }

    /// Not in simulator builds: `bmux_config` writes the saved theme to a real file, and the
    /// catalog is read from simulated ones.
    #[cfg(not(feature = "simulator"))]
    #[test]
    fn a_draft_shows_is_saved_and_deleted() {
        let preferences = Preferences::default();
        let _router = install_test_service_router(router(&preferences, &Arc::new(Mutex::new(0))));
        let folder = crate::tests::temp_theme_dir("saved-look");
        let plugin = activated();
        let mut a = context(1);
        a.connection.config_dir_candidates = vec![folder.display().to_string()];
        current(&plugin, &a);
        let base = gallery(&plugin, &a)
            .themes
            .into_iter()
            .find(|theme| theme.name == "harbor")
            .expect("harbor");
        let mut draft = Draft {
            name: base.name,
            colors: base.colors,
        };
        draft.colors.foreground = "#ffffff".into();
        let token = begin(&plugin, &a);
        let plain = Changes::default;
        show(
            &plugin,
            &a,
            token,
            (preset("harbor"), plain()),
            Some(draft.clone()),
        )
        .expect("shown");
        assert_eq!(shown(&plugin, &a).0, "#ffffff");
        let save = |name: &str, replace| -> Result<(), String> {
            let request = SaveThemeRequest {
                name: name.into(),
                draft: draft.clone(),
                replace,
            };
            invoke(&plugin, &a, "appearance-v1", "save-theme", &request)
        };
        save("harbor", false).expect_err("bundled");
        save("../harbor", false).expect_err("outside");
        save("mine", false).expect("saved");
        save("mine", false).expect_err("there is one");
        save("mine", true).expect("replaced");
        let file = switchy_fs::sync::read_to_string(folder.join("themes/mine.toml")).expect("file");
        assert!(file.contains("\"#ffffff\"") && file.contains("\"mine\""));
        assert!(file.starts_with("# Harbor theme"), "comments stay: {file}");
        let delete = |name: &str| -> Result<(), String> {
            let request = DeleteThemeRequest { name: name.into() };
            invoke(&plugin, &a, "appearance-v1", "delete-theme", &request)
        };
        delete("harbor").expect_err("bundled");
        delete("mine").expect("deleted");
        assert!(!gallery(&plugin, &a).themes.iter().any(|theme| theme.own));
    }
}
