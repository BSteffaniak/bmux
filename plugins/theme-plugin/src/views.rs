//! Attachment-local ownership. The default is a preference, never a live view: only a look kept
//! for all windows ([`appearance`]) is brought to the views that follow the default.
use super::{
    ActiveThemeSource, ConfigScopeTarget, DetachTask, LiveTheme, NativeCommandContext,
    PluginCommandError, ResolvedTheme, ThemeHost, ThemeSelection, ThemeView, active_theme_stack,
    control_contract, looks::Overrides, packages, picker_selection_name, resolve_live_selection,
    scoped_theme_settings_for_target, try_parse_settings,
};
use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_clients_plugin_api::clients_watching_v1::{self, Watching};
use bmux_plugin::HostRuntimeApi;
use bmux_plugin_sdk::HostConnectionInfo;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_shaders_plugin_api::shaders_chosen_v1::{self, Choice, Chosen};
use bmux_shaders_plugin_api::shaders_theme_v1::{self, ThemeShaders};
use control_contract::appearance_v2::Changes;
use control_contract::provides::appearance_origins_v1::v1::AppearanceOriginsV1;
use control_contract::provides::appearance_v1::v1::AppearanceV1;
use control_contract::provides::appearance_v2::v1::AppearanceV2;
use control_contract::provides::appearance_v3::v1::AppearanceV3;
use control_contract::provides::theme_control_v1::v1::ThemeControlV1;
use control_contract::provides::theme_state::v1::ThemeState;
use control_contract::provides::theme_state_v2::v1::ThemeStateV2;
use control_contract::theme_control_v1::Snapshot;
use control_contract::theme_state::Appearance;
use control_contract::theme_state_v2::Look;
use std::collections::BTreeMap;
use std::sync::Arc;
use switchy_thread::sync::Mutex;

mod appearance;
mod installs;

/// The plugin settings and connection roots an activation was handed; every
/// provider body resolves themes with them.
#[derive(Clone)]
struct ActivationRoots {
    settings: Option<bmux_toml::Value>,
    connection: HostConnectionInfo,
}

#[derive(Default)]
pub struct ThemePlugin {
    views: Arc<Mutex<BTreeMap<String, Arc<View>>>>,
    default: Arc<Mutex<Option<Snapshot>>>,
    detach_task: Mutex<Option<DetachTask>>,
    /// Wakes the detach watcher: a view or a preview began.
    watch_views: Arc<switchy_async::sync::Notify>,
    preview_sequence: Arc<switchy_thread::sync::atomic::AtomicU64>,
    /// The external settings providers every view shares (`providers`).
    providers: Arc<super::providers::ExternalProviders>,
    events: switchy_thread::sync::RwLock<Option<Arc<bmux_plugin::EventBus>>>,
    sink: Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>,
    /// The wire sink the activation's host offered, used when no explicit
    /// runtime sink was composed. `None` before activation.
    host_sink: switchy_thread::sync::RwLock<Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>>,
    roots: switchy_thread::sync::RwLock<Option<ActivationRoots>>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs the picker).
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// Previews the kept instance's pickers left unrestored, restored at the
    /// latest when the instance is torn down.
    pending_restores: super::PendingRestores,
    /// The activation's own host services (attributed to this plugin, with no
    /// attachment), held for the activation's lifetime. Expiry of a preview
    /// whose owner stopped renewing it restores through them.
    activation_host: switchy_thread::sync::RwLock<Option<bmux_plugin_sdk::PluginHostServices>>,
    /// The appearance panel of the attachment that keeps this instance, if one does.
    panel: KeptSlot<super::panel::Shown>,
    tasks: switchy_thread::sync::OnceLock<bmux_plugin_sdk::HostAsyncHandle>,
}

impl PresentationContributor for ThemePlugin {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.panel.presentation()
    }
}

fn slot_mut<T>(
    slot: &switchy_thread::sync::RwLock<T>,
) -> std::result::Result<
    switchy_thread::sync::RwLockWriteGuard<'_, T>,
    bmux_plugin_sdk::PluginCommandError,
> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

/// The changes to a theme and the shaders that a view keeps for itself.
#[derive(Clone)]
struct Own {
    changes: Changes,
    effects: Option<Chosen>,
}

/// What a client was told of shaders.
#[derive(Default)]
struct ShaderNews {
    theme: ThemeShaders,
    choice: Choice,
}

struct View {
    // Serializes initialization, mutation, expiry, and effective queries for
    // this view only, across the decoration calls they make.
    operation: Arc<switchy_async::sync::Mutex<()>>,
    state: ThemeView,
    /// The attachment this view belongs to. The view keeps no host services:
    /// a call's services end with that call, so every operation on the view
    /// (expiry included) reaches the host through the services of the owner
    /// call running it.
    owner: switchy_uuid::Uuid,
    sink: Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>,
    closed: switchy_thread::sync::atomic::AtomicBool,
    /// The last appearance delivered; its lock also orders delivery against
    /// [`View::close`], so a closed view is never retained again.
    published: Mutex<Option<super::RuntimeAppearance>>,
    /// The shaders last delivered, under the same lock's order: taken after it.
    published_shaders: Mutex<ShaderNews>,
    explicit: switchy_thread::sync::atomic::AtomicBool,
    scope: Mutex<Option<ConfigScopeTarget>>,
    /// The plugin settings this view last took its theme from. While they are
    /// not the plugin's, the owner's next call brings the view up to date.
    settings: Mutex<Option<bmux_toml::Value>>,
    /// What this view keeps for itself; otherwise it has what all windows have.
    changes: Mutex<Option<Own>>,
    /// Another look was chosen for all windows while this view had a preview.
    behind: switchy_thread::sync::atomic::AtomicBool,
}

impl ThemePlugin {
    fn events(&self) -> Option<Arc<bmux_plugin::EventBus>> {
        self.events.read().ok().and_then(|events| events.clone())
    }

    /// Supply this runtime's event bus and recipient sink.
    ///
    /// Explicit resources never fall back to another process-local host.
    #[must_use]
    pub fn with_runtime(
        events: Arc<bmux_plugin::EventBus>,
        sink: Arc<dyn bmux_plugin_sdk::WireEventSink>,
    ) -> Self {
        let mut plugin = Self::default();
        plugin.events = switchy_thread::sync::RwLock::new(Some(events));
        plugin.sink = Some(sink);
        plugin
    }

    fn selected_sink(&self) -> Option<Arc<dyn bmux_plugin_sdk::WireEventSink>> {
        self.sink
            .clone()
            .or_else(|| self.host_sink.read().ok().and_then(|sink| sink.clone()))
    }

    /// Stand in for the roots an activation hands the plugin.
    #[cfg(test)]
    pub(crate) fn bind_roots_for_test(
        &self,
        settings: Option<bmux_toml::Value>,
        connection: HostConnectionInfo,
    ) {
        *self.roots.write().expect("roots") = Some(ActivationRoots {
            settings,
            connection,
        });
    }

    /// The host a provider body runs with: the invocation's services and
    /// caller, and the activation's settings and connection roots.
    fn host(&self, cx: &Call) -> author::Result<ThemeHost> {
        let services = cx.require_host("theme")?.clone();
        let roots = self
            .roots
            .read()
            .ok()
            .and_then(|roots| roots.clone())
            .ok_or_else(|| author::Error::unavailable("theme plugin is not active"))?;
        Ok(ThemeHost {
            services,
            caller_client_id: cx.caller_client_id(),
            settings: roots.settings,
            connection: roots.connection,
            look: Overrides::default(),
        })
    }

    fn view(&self, host: &ThemeHost) -> author::Result<Arc<View>> {
        let client = host
            .caller_client_id
            .filter(|id| !id.is_nil())
            .ok_or_else(|| author::Error::failed("theme operation requires an attachment"))?;
        let owner = client.to_string();
        let mut views = self
            .views
            .lock()
            .map_err(|_| author::Error::failed("theme view registry requires recovery"))?;
        Ok(Arc::clone(views.entry(owner).or_insert_with(|| {
            self.watch_views.notify_one();
            Arc::new(View {
                operation: Arc::default(),
                state: ThemeView {
                    preview_sequence: Arc::clone(&self.preview_sequence),
                    providers: Arc::clone(&self.providers),
                    ..ThemeView::default()
                },
                owner: client,
                sink: self.selected_sink(),
                closed: switchy_thread::sync::atomic::AtomicBool::new(false),
                published: Mutex::new(None),
                published_shaders: Mutex::default(),
                explicit: switchy_thread::sync::atomic::AtomicBool::new(false),
                scope: Mutex::new(None),
                settings: Mutex::new(host.settings.clone()),
                changes: Mutex::new(None),
                behind: switchy_thread::sync::atomic::AtomicBool::new(false),
            })
        })))
    }

    /// The caller's view, held for this operation: expired previews are
    /// restored first.
    async fn enter_view(
        &self,
        cx: &Call,
    ) -> author::Result<(
        Arc<View>,
        ThemeHost,
        switchy_async::sync::OwnedMutexGuard<()>,
    )> {
        let mut host = self.host(cx)?;
        let view = self.view(&host)?;
        let operation = Arc::clone(&view.operation).lock_owned().await;
        if view
            .closed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Err(author::Error::failed("theme view is closed"));
        }
        let own = view
            .changes
            .lock()
            .map_err(|_| author::Error::failed("theme view requires recovery"))?
            .clone();
        if let Some(own) = own {
            host.look.borders = Some(own.changes);
            host.look.effects = Some(Choice {
                chosen: own.effects,
            });
        }
        view.expire(&host).await;
        Ok((view, host, operation))
    }

    /// [`Self::enter_view`], initialized with the unscoped baseline, for a
    /// theme-control operation; refused once a rollback failed.
    async fn enter_control(
        &self,
        cx: &Call,
    ) -> author::Result<(
        Arc<View>,
        ThemeHost,
        switchy_async::sync::OwnedMutexGuard<()>,
    )> {
        let (view, host, operation) = self.enter_view(cx).await?;
        view.initialize(&host, None)
            .await
            .map_err(author::Error::failed)?;
        view.state.check_recovery().map_err(author::Error::failed)?;
        Ok((view, host, operation))
    }

    /// The caller's effective appearance, or the baseline for a call with
    /// no attachment.
    async fn appearance(
        &self,
        cx: &Call,
        target: Option<ConfigScopeTarget>,
    ) -> author::Result<super::RuntimeAppearance> {
        let host = self.host(cx)?;
        if host.caller_client_id.is_none() {
            return host
                .blocking("theme-baseline-appearance", move |host| {
                    resolve_baseline_appearance(host, target)
                })
                .await
                .and_then(|result| result)
                .map_err(author::Error::failed);
        }
        let (view, host, _operation) = self.enter_view(cx).await?;
        view.initialize(&host, target)
            .await
            .map_err(author::Error::failed)?;
        view.publish().await;
        view.effective()
            .await
            .map(|theme| theme.appearance)
            .map_err(author::Error::failed)
    }

    /// Go on with changed settings. Every view follows them when its owner
    /// calls next, with the host services of that call; the attachments do so
    /// when the host tells them that a plugin changed.
    async fn settings_changed(&self, settings: Option<bmux_toml::Value>) -> author::Result<()> {
        try_parse_settings(settings.as_ref()).map_err(author::Error::failed)?;
        let services = slot_mut(&self.activation_host)?.clone();
        let connection = slot_mut(&self.roots)?
            .as_ref()
            .map(|roots| roots.connection.clone());
        if let (Some(services), Some(connection)) = (services, connection) {
            let host = ThemeHost {
                services,
                caller_client_id: None,
                settings: settings.clone(),
                connection,
                look: Overrides::default(),
            };
            host.blocking("theme-check-settings", check_theme)
                .await
                .and_then(|checked| checked)
                .map_err(author::Error::failed)?;
        }
        if let Some(roots) = slot_mut(&self.roots)?.as_mut() {
            roots.settings = settings;
        }
        // Worked out again when it is asked for.
        *self
            .default
            .lock()
            .map_err(|_| author::Error::failed("default requires recovery"))? = None;
        Ok(())
    }

    fn watch_detach(&self) {
        let Ok(mut task) = self.detach_task.lock() else {
            return;
        };
        if task.is_some() || !bmux_plugin_sdk::rt::runtime_available() {
            return;
        }
        let views = Arc::clone(&self.views);
        let Some(bus) = self.events() else {
            return;
        };
        let activation_host = self
            .activation_host
            .read()
            .ok()
            .and_then(|host| host.clone());
        let sink = self.selected_sink();
        let providers = Arc::clone(&self.providers);
        let watch_views = Arc::clone(&self.watch_views);
        *task = Some(DetachTask(bmux_plugin_sdk::rt::spawn_named(
            "theme-view-detach",
            async move {
                // Who is attached. `None` without the clients plugin.
                let mut attached = None;
                // An incompatible channel fails at once and every time: then the clock serves.
                let mut refused = false;
                let watching = clients_watching_v1::STATE_KIND;
                loop {
                    let timed = needs_watching(&views, attached.as_ref()).await;
                    switchy_async::select! {
                        () = bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_secs(1)), if timed => {}
                        () = watch_views.notified() => continue,
                        ready = bus.subscribe_state_when_registered::<Watching>(&watching), if attached.is_none() && !refused => {
                            match ready {
                                Ok((_, receiver)) => attached = Some(receiver),
                                Err(_) => refused = true,
                            }
                            continue;
                        }
                        changed = async { match attached.as_mut() {
                            Some(attached) => attached.changed().await.is_ok(),
                            None => std::future::pending().await,
                        }} => if !changed { attached = None; },
                    }
                    let mut retired = Vec::new();
                    // Transport liveness works even when the optional clients facade is absent.
                    if let Some(sink) = &sink {
                        retired.extend(retire_disconnected(&views, sink.as_ref()));
                    }
                    // Sink work never runs under the registry lock.
                    for view in retired {
                        view.close();
                        // After any operation still running on the view, so
                        // nothing it displays is claimed again once released.
                        let _operation = view.operation.lock().await;
                        release_view_providers(&providers, activation_host.as_ref(), view.owner)
                            .await;
                    }
                    // A preview whose owner stopped renewing it (its
                    // attachment is stuck) reverts here, without a call from
                    // that owner; the owner's own calls still restore it first
                    // when they come (`enter_view`).
                    if let Some(host) = &activation_host {
                        expire_unattended_previews(&views, host).await;
                    }
                }
            },
        )));
    }
}

impl Plugin for ThemePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ThemeState>()
            .provide::<dyn ThemeStateV2>()
            .provide::<dyn ThemeControlV1>()
            .provide::<dyn AppearanceV1>()
            .provide::<dyn AppearanceV2>()
            .provide::<dyn AppearanceV3>()
            .provide::<dyn AppearanceOriginsV1>()
            // Each attachment keeps an instance for its panel.
            .extend::<presentation_v1::Point>()
            .commands::<dyn control_contract::Commands>()
            .on_settings(Self::settings_changed);
    }

    // Lifecycle hooks are `async fn` by signature; activation only binds the
    // activation's host mechanisms and starts the detach watcher.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        // No lifecycle call applies theme/appearance globally. An explicit
        // runtime bus wins; otherwise use the bus this activation was handed.
        if self.events().is_none() {
            *slot_mut(&self.events)? = bmux_plugin::activation_event_bus(&context);
        }
        if self.sink.is_none() {
            *slot_mut(&self.host_sink)? =
                bmux_plugin::wire_events::WireEventPort::for_activation(&context.capabilities)
                    .map(bmux_plugin::wire_events::WireEventPort::into_sink);
        }
        *slot_mut(&self.roots)? = Some(ActivationRoots {
            settings: context.settings,
            connection: context.connection,
        });
        *slot_mut(&self.activation_host)? = cx.host().ok();
        // The instance an attachment keeps (its frontend component, or the
        // one component a dynamic library exports) opens the picker with the
        // attachment's ports; other instances have none, and the picker then
        // reports itself unavailable.
        if let Err(error) = self.frontend.activate(cx.lifecycle()) {
            switchy_log::debug!(error = %error.message, "theme activation has no prompt ports");
        }
        if let Some(tasks) = cx.tasks() {
            let _ = self.tasks.set(tasks.clone());
        }
        self.mount_panel(cx)?;
        self.watch_installs(cx)?;
        self.watch_detach();
        Ok(())
    }

    fn deactivate(
        &self,
        cx: &mut Deactivation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        // The host aborted this activation's picker tasks before this hook.
        // A picker aborted mid-preview could not spawn its cleanup; restore
        // its preview now through the route it captured from its command,
        // which this instance still retains, so an attachment that stays
        // connected gets its theme back.
        let released = self
            .frontend
            .close(cx.lifecycle())
            .and_then(|()| self.frontend.drained(cx.lifecycle()));
        self.panel.clear();
        let pending = self.pending_restores.clone();
        let providers = Arc::clone(&self.providers);
        let activation_host = self
            .activation_host
            .read()
            .ok()
            .and_then(|host| host.clone());
        async move {
            pending.restore_all().await;
            // No view displays anything once the plugin is gone: return the
            // external settings providers to their defaults.
            if let Err(error) = providers.release_all(activation_host.as_ref()).await {
                switchy_log::warn!(%error, "external settings providers were not reset");
            }
            released
        }
    }
}

/// Theme commands act for the attachment that runs them.
fn require_attachment(context: &NativeCommandContext) -> Result<(), PluginCommandError> {
    if context.caller_client_id.is_none() {
        return Err(PluginCommandError::unavailable(
            "theme command requires an attachment; use explicit default control for persistence",
        ));
    }
    Ok(())
}

impl control_contract::Commands for ThemePlugin {
    async fn pick_theme(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let section = crate::panel::section_named(&context.arguments);
        // A command line has no window of its own.
        if self.frontend.ports().is_err() && context.invocation_source.is_cli() {
            return appearance::open_in_window(cx, &context.arguments).await;
        }
        require_attachment(&context)?;
        let ports = self.frontend.ports().map_err(|error| {
            PluginCommandError::unavailable(format!(
                "theme picker requires an attachment's prompt host: {}",
                error.message
            ))
        })?;
        if self.panel.presentation().is_some() {
            return self.open_panel(cx, &context, ports, section).await;
        }
        super::pick_theme(cx, context, ports, self.pending_restores.clone()).await
    }

    async fn show_theme(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        require_attachment(&context)?;
        super::show_theme(cx, &context).await
    }

    async fn refresh_theme(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        require_attachment(&context)?;
        super::refresh_theme(cx).await
    }
}

impl ThemeState for ThemePlugin {
    async fn active_appearance(&self, cx: &Call) -> author::Result<Appearance> {
        self.appearance(cx, None).await.map(Into::into)
    }

    async fn active_appearance_for_cwd(
        &self,
        cx: &Call,
        cwd: String,
    ) -> author::Result<Appearance> {
        self.appearance(cx, Some(ConfigScopeTarget::with_cwd("pane", cwd)))
            .await
            .map(Into::into)
    }

    async fn active_appearance_for_scope(
        &self,
        cx: &Call,
        scope: String,
        attributes: BTreeMap<String, String>,
    ) -> author::Result<Appearance> {
        self.appearance(
            cx,
            Some(ConfigScopeTarget {
                name: scope,
                attributes,
            }),
        )
        .await
        .map(Into::into)
    }
}

impl ThemeStateV2 for ThemePlugin {
    async fn active_look(&self, cx: &Call) -> author::Result<Look> {
        self.appearance(cx, None).await.map(Into::into)
    }

    async fn active_look_for_cwd(&self, cx: &Call, cwd: String) -> author::Result<Look> {
        self.appearance(cx, Some(ConfigScopeTarget::with_cwd("pane", cwd)))
            .await
            .map(Into::into)
    }
}

// Failures keep their messages; the generic `provider_failed` code replaces
// the hand-picked codes, which no caller inspects. Every operation on a view
// publishes the view's appearance afterwards, as the hand-routed table did.
impl ThemeControlV1 for ThemePlugin {
    async fn apply_external_form(
        &self,
        cx: &Call,
        expected_revision: u64,
        provider: String,
        json: Vec<u8>,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view
            .state
            .apply_external_form(&host, expected_revision, &provider, &json)
            .await;
        view.publish().await;
        Ok(result)
    }

    async fn current_default(&self, cx: &Call) -> author::Result<Snapshot> {
        let host = self.host(cx)?;
        let default = Arc::clone(&self.default);
        host.blocking("theme-current-default", move |host| {
            default_snapshot(&default, host)
        })
        .await
        .and_then(|result| result)
        .map_err(author::Error::failed)
    }

    async fn select_default(
        &self,
        cx: &Call,
        expected_revision: u64,
        selection: ThemeSelection,
    ) -> author::Result<Result<Snapshot, String>> {
        let host = self.host(cx)?;
        let default = Arc::clone(&self.default);
        host.blocking("theme-select-default", move |host| {
            select_default(&default, host, expected_revision, selection)
        })
        .await
        .map_err(author::Error::failed)
    }

    async fn reset_view(
        &self,
        cx: &Call,
        expected_revision: u64,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, mut host, _operation) = self.enter_view(cx).await?;
        view.forget_changes(&mut host);
        view.initialize(&host, None)
            .await
            .map_err(author::Error::failed)?;
        let result = match view.state.current_settings(&host) {
            Ok(settings) => match host
                .blocking("theme-reset-view", move |host| {
                    let catalog = packages::catalog(&host.connection);
                    baseline_selection(host, &settings, &catalog)
                })
                .await
                .and_then(|result| result)
            {
                Ok(selection) => {
                    view.state
                        .select_live_theme(&host, expected_revision, selection)
                        .await
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        if result.is_ok() {
            view.explicit
                .store(false, switchy_thread::sync::atomic::Ordering::Release);
            view.publish().await;
        }
        Ok(result)
    }

    async fn current(&self, cx: &Call) -> author::Result<Snapshot> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let current = view
            .state
            .current(&host)
            .await
            .map_err(author::Error::failed)?;
        view.publish().await;
        Ok(current)
    }

    async fn select(
        &self,
        cx: &Call,
        expected_revision: u64,
        selection: ThemeSelection,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view
            .state
            .select_live_theme(&host, expected_revision, selection)
            .await;
        Ok(view.settle_explicit(result).await)
    }

    async fn refresh(
        &self,
        cx: &Call,
        expected_revision: u64,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view
            .state
            .refresh_live_theme(&host, expected_revision)
            .await;
        view.publish().await;
        Ok(result)
    }

    async fn begin_preview(
        &self,
        cx: &Call,
        expected_revision: u64,
    ) -> author::Result<Result<u64, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view.state.begin_preview(&host, expected_revision).await;
        self.watch_views.notify_one();
        view.publish().await;
        Ok(result)
    }

    async fn preview(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
    ) -> author::Result<Result<(), String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view.state.preview_theme(&host, token, &selection).await;
        view.publish().await;
        Ok(result)
    }

    async fn cancel_preview(&self, cx: &Call, token: u64) -> author::Result<Result<(), String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view.state.cancel_preview(&host, token).await;
        view.catch_up(&host).await;
        view.publish().await;
        Ok(result)
    }

    async fn confirm_preview(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view.state.confirm_preview(&host, token, selection).await;
        Ok(view.settle_explicit(result).await)
    }

    async fn renew_preview(&self, cx: &Call, token: u64) -> author::Result<Result<(), String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view.state.renew_preview(&host, token).await;
        view.publish().await;
        Ok(result)
    }

    async fn set_component_settings(
        &self,
        cx: &Call,
        expected_revision: u64,
        provider: String,
        json: Vec<u8>,
    ) -> author::Result<Result<Snapshot, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let result = view
            .state
            .set_component_settings(&host, expected_revision, &provider, &json)
            .await;
        Ok(view.settle_explicit(result).await)
    }
}

fn default_snapshot(
    default: &Mutex<Option<Snapshot>>,
    host: &ThemeHost,
) -> Result<Snapshot, String> {
    let mut default = default.lock().map_err(|_| "default requires recovery")?;
    if default.is_none() {
        let settings = try_parse_settings(host.settings.as_ref())?;
        let catalog = packages::catalog(&host.connection);

        *default = Some(Snapshot {
            revision: 0,
            selection: baseline_selection(host, &settings, &catalog)?,
        });
    }
    default
        .clone()
        .ok_or_else(|| "default theme not found".into())
}

fn select_default(
    default: &Mutex<Option<Snapshot>>,
    host: &ThemeHost,
    expected: u64,
    selection: ThemeSelection,
) -> Result<Snapshot, String> {
    default_snapshot(default, host)?;
    let mut default = default.lock().map_err(|_| "default requires recovery")?;
    let current = default.as_ref().ok_or("default theme not found")?;
    if current.revision != expected {
        return Err("stale default revision".into());
    }
    let revision = expected
        .checked_add(1)
        .ok_or("default revision exhausted")?;
    let settings = try_parse_settings(host.settings.as_ref())?;
    let catalog = packages::catalog(&host.connection);
    // Validate without applying extension/provider state to any attachment.
    resolve_live_selection(host, &catalog, &selection, &settings)?;
    let record = super::PersistedThemeSelection {
        version: 1,
        preset: match &selection {
            ThemeSelection::Configured => None,
            ThemeSelection::Preset { name } => Some(name.clone()),
        },
    };
    host.storage_set(&bmux_plugin_sdk::StorageSetRequest::new(
        bmux_plugin_sdk::storage_key!("default_theme"),
        serde_json::to_vec(&record).map_err(|error| error.to_string())?,
    ))
    .map_err(|error| error.to_string())?;
    let snapshot = Snapshot {
        revision,
        selection,
    };
    *default = Some(snapshot.clone());
    drop(default);
    Ok(snapshot)
}

/// Whether the clock has something to tell the detach watcher: a preview can expire, or a view's
/// owner is not known to be attached, so its connection may end without a word.
async fn needs_watching(
    views: &Mutex<BTreeMap<String, Arc<View>>>,
    attached: Option<&switchy_async::sync::watch::Receiver<Arc<Watching>>>,
) -> bool {
    let views = match views.lock() {
        Ok(views) => views.values().cloned().collect::<Vec<_>>(),
        Err(_) => return false,
    };
    let attached = attached.map(|attached| attached.borrow().clone());
    for view in views {
        let known = attached.as_ref().is_some_and(|attached| {
            attached.watched.contains(&view.owner) || attached.unwatched.contains(&view.owner)
        });
        if !known || view.state.preview.lock().await.is_some() {
            return true;
        }
    }
    false
}

// Snapshot before consulting the sink: no transport calls under the registry lock.
// Unknown liveness is not evidence of detachment.
fn retire_disconnected(
    views: &Mutex<BTreeMap<String, Arc<View>>>,
    sink: &dyn bmux_plugin_sdk::WireEventSink,
) -> Vec<Arc<View>> {
    let snapshot = match views.lock() {
        Ok(views) => views
            .iter()
            .map(|(owner, view)| (owner.clone(), Arc::clone(view)))
            .collect::<Vec<_>>(),
        Err(_) => return Vec::new(),
    };
    let disconnected = snapshot
        .into_iter()
        .filter(|(_, view)| sink.is_connected(view.owner) == Some(false))
        .collect::<Vec<_>>();
    let Ok(mut registry) = views.lock() else {
        return Vec::new();
    };
    let mut retired = Vec::new();
    for (owner, view) in disconnected {
        if registry
            .get(&owner)
            .is_some_and(|current| Arc::ptr_eq(current, &view))
        {
            registry.remove(&owner);
            retired.push(view);
        }
    }
    drop(registry);
    retired
}

/// Restore every expired preview through the activation's own services: the
/// decoration plugin lets the theme coordinator (and only it) restore the
/// checkpoint it made for that preview's owner without a call from the owner.
async fn expire_unattended_previews(
    views: &Mutex<BTreeMap<String, Arc<View>>>,
    host: &bmux_plugin_sdk::PluginHostServices,
) {
    let snapshot = match views.lock() {
        Ok(registry) => registry.values().cloned().collect::<Vec<_>>(),
        Err(_) => return,
    };
    for view in snapshot {
        let _operation = view.operation.lock().await;
        view.expire_unattended(host).await;
    }
}

impl View {
    fn selected_sink(&self) -> Option<Arc<dyn bmux_plugin_sdk::WireEventSink>> {
        self.sink.clone()
    }

    /// Publish the view's appearance, then return `result`, marking the
    /// selection explicit when a mutation succeeded (rejected mutations do
    /// not pin a baseline).
    async fn settle_explicit<T>(&self, result: Result<T, String>) -> Result<T, String> {
        if result.is_ok() {
            self.explicit
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
        }
        self.publish().await;
        result
    }

    async fn publish(&self) {
        if self
            .closed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let result = match self.effective().await {
            Ok(theme) => self.deliver(theme.appearance).and_then(|()| {
                self.deliver_shaders(crate::shaders::of_theme(&theme.plugins), theme.effects)
            }),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            switchy_log::warn!(%error, "private appearance delivery failed; authoritative state remains queryable");
        }
    }

    fn deliver(&self, appearance: super::RuntimeAppearance) -> Result<(), String> {
        let mut published = self
            .published
            .lock()
            .map_err(|_| "appearance publication cache poisoned")?;
        // Checked under the publication lock, which `close` takes too.
        if self
            .closed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
            || published.as_ref() == Some(&appearance)
        {
            return Ok(());
        }
        let payload = serde_json::to_vec(&appearance).map_err(|error| error.to_string())?;
        let sink = self
            .selected_sink()
            .ok_or("targeted appearance delivery unavailable")?;
        sink.publish_retained_to(
            self.owner,
            super::RUNTIME_APPEARANCE_STATE_KIND.as_str().to_string(),
            payload,
        )
        .map_err(|error| error.to_string())?;
        *published = Some(appearance);
        drop(published);
        Ok(())
    }

    /// Tells the client which shaders the theme asks for, and which were chosen instead. What
    /// nobody ever asked for or chose is not sent.
    fn deliver_shaders(&self, theme: ThemeShaders, chosen: Option<Chosen>) -> Result<(), String> {
        // `close` takes it too, as in `deliver`.
        let order = self
            .published
            .lock()
            .map_err(|_| "appearance publication cache poisoned")?;
        let mut told = self
            .published_shaders
            .lock()
            .map_err(|_| "shader publication cache poisoned")?;
        if self
            .closed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let choice = Choice { chosen };
        // The choice first: a window that has one does not look at the theme's.
        if told.choice != choice {
            self.tell(&shaders_chosen_v1::STATE_KIND, &choice)?;
            told.choice = choice;
        }
        if told.theme != theme {
            self.tell(&shaders_theme_v1::STATE_KIND, &theme)?;
            told.theme = theme;
        }
        drop(told);
        drop(order);
        Ok(())
    }

    /// Keep a value for the client, in place of the last one of its kind.
    fn tell(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
        value: &impl serde::Serialize,
    ) -> Result<(), String> {
        let payload = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        self.selected_sink()
            .ok_or("targeted shader delivery unavailable")?
            .publish_retained_to(self.owner, kind.as_str().to_owned(), payload)
            .map_err(|error| error.to_string())
    }

    fn close(&self) {
        // Serialize clear after any in-flight delivery, preventing late re-retention.
        let published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.closed
            .store(true, switchy_thread::sync::atomic::Ordering::Release);
        if let Some(sink) = self.selected_sink()
            && let Err(error) =
                sink.clear_retained_to(self.owner, super::RUNTIME_APPEARANCE_STATE_KIND.as_str())
        {
            switchy_log::warn!(%error, "private appearance cleanup failed");
        }
        let shaders = self
            .published_shaders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let told = [
            (
                shaders.theme != ThemeShaders::default(),
                shaders_theme_v1::STATE_KIND,
            ),
            (
                shaders.choice != Choice::default(),
                shaders_chosen_v1::STATE_KIND,
            ),
        ];
        for (_, kind) in told.into_iter().filter(|(told, _)| *told) {
            if let Some(sink) = self.selected_sink()
                && let Err(error) = sink.clear_retained_to(self.owner, kind.as_str())
            {
                switchy_log::warn!(%error, "private shader cleanup failed");
            }
        }
        drop(shaders);
        drop(published);
    }

    /// Bring the view up to date: its first theme, that of another `target`,
    /// or that of changed plugin settings.
    async fn initialize(
        &self,
        host: &ThemeHost,
        target: Option<ConfigScopeTarget>,
    ) -> Result<(), String> {
        let stale = self.state.selection.lock().await.is_some()
            && (self.behind.load(switchy_thread::sync::atomic::Ordering::Acquire)
                || self
                    .settings
                    .lock()
                    .is_ok_and(|settings| *settings != host.settings))
            // A preview goes back to what it was opened on; the settings
            // wait until then.
            && self.state.preview.lock().await.is_none();
        if !stale {
            return self.settle(host, target, false).await;
        }
        let lock = || {
            self.state
                .refreshed_settings
                .lock()
                .map_err(|_| "settings require recovery".to_owned())
        };
        let previous = lock()?.clone();
        let settled = self.settle(host, target, true).await;
        self.behind
            .store(false, switchy_thread::sync::atomic::Ordering::Release);
        self.settings
            .lock()
            .map_err(|_| "settings require recovery")?
            .clone_from(&host.settings);
        if let Err(error) = settled {
            // The view has a theme that works, so it keeps that one.
            switchy_log::warn!(%error, "changed theme settings not applied");
            *lock()? = previous;
        }
        Ok(())
    }

    async fn settle(
        &self,
        host: &ThemeHost,
        target: Option<ConfigScopeTarget>,
        outdated: bool,
    ) -> Result<(), String> {
        let mut state = self.state.selection.lock().await;
        let changed = {
            let scope = self.scope.lock().map_err(|_| "scope requires recovery")?;
            target
                .as_ref()
                .is_some_and(|target| scope.as_ref() != Some(target))
        };
        if state.is_some() && !changed && !outdated {
            return Ok(());
        }
        let target = if outdated && target.is_none() {
            self.scope
                .lock()
                .map_err(|_| "scope requires recovery")?
                .clone()
        } else {
            target
        };
        let revision = state.as_ref().map_or(0, |live| {
            live.snapshot.revision.saturating_add(u64::from(outdated))
        });
        let settings = if let Some(target) = target.clone() {
            host.blocking("theme-scoped-settings", move |host| {
                scoped_theme_settings_for_target(host, target)
            })
            .await??
        } else {
            try_parse_settings(host.settings.as_ref())?
        };
        if outdated {
            // Naming another theme in the configuration chooses it here too;
            // any other setting leaves the user's choice alone.
            let before = self.state.current_settings(host)?;
            if (&before.theme, &before.themes) != (&settings.theme, &settings.themes) {
                self.explicit
                    .store(false, switchy_thread::sync::atomic::Ordering::Release);
            }
        }
        // Latest requested baseline is independent of an explicit/preview overlay.
        *self
            .state
            .refreshed_settings
            .lock()
            .map_err(|_| "settings require recovery")? =
            Some(bmux_toml::to_value(&settings).map_err(|error| error.to_string())?);
        if target.is_some() {
            self.scope
                .lock()
                .map_err(|_| "scope requires recovery")?
                .clone_from(&target);
        }
        if state.is_some()
            && !outdated
            && (self
                .explicit
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
                || self.state.preview.lock().await.is_some())
        {
            return Ok(());
        }
        let explicit = self
            .explicit
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
            .then(|| state.as_ref().map(|live| live.snapshot.selection.clone()))
            .map(|chosen| chosen.ok_or("theme not initialized"))
            .transpose()?;
        let settings_value = bmux_toml::to_value(&settings).map_err(|error| error.to_string())?;
        let (selection, resolved) = host
            .blocking("theme-initialize", move |host| {
                let catalog = packages::catalog(&host.connection);
                let selection = match explicit {
                    Some(selection) => selection,
                    None => baseline_selection(host, &settings, &catalog)?,
                };
                let resolved = super::looks::resolve(host, &catalog, &selection, &settings)?;
                Ok::<_, String>((selection, resolved))
            })
            .await??;
        self.state
            .apply_theme(host, &resolved, &["bmux.decoration".into()])
            .await?;
        // Store scoped settings in the view so later mutations use the same baseline.
        *self
            .state
            .refreshed_settings
            .lock()
            .map_err(|_| "settings require recovery")? = Some(settings_value);
        *state = Some(LiveTheme {
            snapshot: control_contract::theme_control_v1::Snapshot {
                revision,
                selection,
            },
            resolved,
        });
        if target.is_some() {
            *self.scope.lock().map_err(|_| "scope requires recovery")? = target;
        }
        drop(state);
        self.publish().await;
        Ok(())
    }

    /// Restore an expired preview whose owner made no call: through the
    /// activation's own services, naming the owner whose checkpoint the theme
    /// made. A failed restoration leaves the view needing recovery, as a
    /// failed call-based restore does.
    async fn expire_unattended(&self, host: &bmux_plugin_sdk::PluginHostServices) {
        let mut preview = self.state.preview.lock().await;
        if preview
            .as_ref()
            .is_none_or(|preview| switchy_time::Instant::now() < preview.expires_at)
        {
            return;
        }
        let restored =
            bmux_decoration_plugin_api::decoration_checkpoint_recovery::v1::Client::remote(
                host.clone(),
            )
            .restore_view_script_state_for(self.owner)
            .await
            .map_err(|error| error.to_string())
            .and_then(|restored| restored);
        let restored = match (restored, preview.as_ref()) {
            (Ok(()), Some(expired)) => {
                self.state
                    .providers
                    .sync(host, Some(self.owner), &expired.original.resolved)
                    .await
            }
            (restored, _) => restored,
        };
        if restored.is_ok() {
            *preview = None;
            drop(preview);
            self.publish().await;
        } else {
            drop(preview);
            self.state
                .recovery_required
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
            switchy_log::warn!(?restored, "unattended preview expiry requires recovery");
        }
    }

    /// Restore an expired preview through `host`, the services of a call the
    /// view's owner is making now.
    async fn expire(&self, host: &ThemeHost) {
        let expired = self
            .state
            .preview
            .lock()
            .await
            .as_ref()
            .and_then(|preview| {
                (switchy_time::Instant::now() >= preview.expires_at).then_some(preview.token)
            });
        if let Some(token) = expired {
            if let Err(error) = self.state.cancel_preview(host, token).await {
                switchy_log::warn!(%error, "view preview expiry requires recovery");
            } else {
                self.publish().await;
            }
        }
    }

    async fn effective(&self) -> Result<ResolvedTheme, String> {
        if self
            .state
            .recovery_required
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Err("theme view requires recovery".into());
        }
        if let Some(preview) = self.state.preview.lock().await.as_ref() {
            return Ok(preview.displayed.clone());
        }
        self.state
            .selection
            .lock()
            .await
            .as_ref()
            .map(|live| live.resolved.clone())
            .ok_or_else(|| "theme not initialized".into())
    }
}

// A separate atomic preference distinguishes explicit defaults from legacy picker
// preferences without reinterpreting declared_on_connect or rewriting old data.
fn explicit_default(
    context: &(impl bmux_plugin::HostRuntimeApi + ?Sized),
) -> Result<Option<ThemeSelection>, String> {
    let bytes = context
        .storage_get(&bmux_plugin_sdk::StorageGetRequest::new(
            bmux_plugin_sdk::storage_key!("default_theme"),
        ))
        .map_err(|error| error.to_string())?
        .value;
    bytes
        .map(|bytes| {
            super::decode_theme_selection(&bytes).map(|preset| {
                preset.map_or(ThemeSelection::Configured, |name| ThemeSelection::Preset {
                    name,
                })
            })
        })
        .transpose()
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;

fn baseline_selection(
    host: &ThemeHost,
    settings: &super::ThemePluginSettings,
    catalog: &[super::ThemeCatalogEntry],
) -> Result<ThemeSelection, String> {
    match explicit_default(host)? {
        // The package it came with was removed.
        Some(ThemeSelection::Preset { name })
            if name.contains('/') && super::theme_by_name(catalog, &name).is_none() =>
        {
            switchy_log::warn!(theme = %name, "the chosen theme is not installed; using the configured one");
            return Ok(ThemeSelection::Configured);
        }
        Some(selection) => return Ok(selection),
        None => {}
    }
    let active = active_theme_stack(host, settings, catalog).ok_or("default theme not found")?;
    if active.source == ActiveThemeSource::Persisted {
        ThemeSelection::from_picker_value(&picker_selection_name(&active))
            .ok_or_else(|| "invalid default".into())
    } else {
        Ok(ThemeSelection::Configured)
    }
}

/// Whether a view can show a theme with the plugin's settings. They may name
/// one that is not there, unless the user's own choice comes before it.
fn check_theme(host: &ThemeHost) -> Result<(), String> {
    let settings = try_parse_settings(host.settings.as_ref())?;
    let catalog = packages::catalog(&host.connection);
    let selection = baseline_selection(host, &settings, &catalog)?;
    super::resolve_picker_value(&catalog, &selection.picker_value(), &settings)
        .map(|_| ())
        .ok_or_else(|| {
            format!(
                "theme not found: {}",
                super::declared_theme_stack(&settings).join(", ")
            )
        })
}

fn resolve_baseline_appearance(
    host: &ThemeHost,
    target: Option<ConfigScopeTarget>,
) -> Result<super::RuntimeAppearance, String> {
    let settings = if let Some(target) = target {
        scoped_theme_settings_for_target(host, target)?
    } else {
        try_parse_settings(host.settings.as_ref())?
    };
    let catalog = packages::catalog(&host.connection);
    let selection = baseline_selection(host, &settings, &catalog)?;
    resolve_live_selection(host, &catalog, &selection, &settings).map(|theme| theme.appearance)
}

/// Release the external settings providers a detached view displayed,
/// through the activation's own services (the view's attachment is gone).
async fn release_view_providers(
    providers: &super::providers::ExternalProviders,
    activation_host: Option<&bmux_plugin_sdk::PluginHostServices>,
    owner: switchy_uuid::Uuid,
) {
    if let Err(error) = providers.release(activation_host, owner).await {
        switchy_log::warn!(%error, %owner, "detached view's settings providers were not reset");
    }
}

impl Drop for ThemePlugin {
    fn drop(&mut self) {
        if let Ok(task) = self.detach_task.get_mut() {
            task.take();
        }
        let retired = self
            .views
            .lock()
            .map_or_default(|mut views| std::mem::take(&mut *views));
        for view in retired.values() {
            view.close();
        }
    }
}
