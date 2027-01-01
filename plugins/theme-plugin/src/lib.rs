#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bmux_appearance::{
    RUNTIME_APPEARANCE_STATE_KIND, RuntimeAppearance, RuntimeAppearancePatch,
    RuntimeBorderAppearancePatch, RuntimeContentBlendPatch, RuntimeContentEffectBgPredicate,
    RuntimeContentEffectPatch, RuntimeContentEffectScope, RuntimeStatusAppearancePatch,
};
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigScopeTarget, ScopedConfigLoadRequest};
use bmux_plugin::action_dispatch::ActionDispatchPort;
use bmux_plugin::activation_ports::Ports;
use bmux_plugin::prompt::PromptPort;
use bmux_plugin::{HostRuntimeApi, ServiceCaller};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    HostConnectionInfo, PromptEvent, PromptResponse, PromptValue, ServiceKind, StorageGetRequest,
    StorageKey,
};
use bmux_shaders_plugin_api::shaders_chosen_v1::Chosen;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use switchy_log::{info, warn};

mod appearance_wire;
mod looks;
mod packages;
mod panel;
mod presets;
mod providers;
mod shaders;
mod views;
pub use packages::check_package;
pub use views::ThemePlugin;

/// Theme contract bindings and the plugin declaration generated from its
/// BPDL package.
pub mod control_contract {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/theme-plugin.bpdl",
        manifest: true,
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
            shaders: {
                schema: ::bmux_shaders_plugin_api::export_schema,
                crate_path: ::bmux_shaders_plugin_api,
            },
            snapshot: {
                schema: ::bmux_snapshot_plugin_api::export_schema,
                crate_path: ::bmux_snapshot_plugin_api,
            },
            theme_settings: {
                schema: ::bmux_theme_plugin_api::export_schema,
                crate_path: ::bmux_theme_plugin_api,
            },
        },
    }
}

pub use control_contract::theme_state::SERVICE_CONTRACT;
/// Generated interface identity for checked `theme-state` calls.
///
/// After negotiating `core.service_contract.v2`, callers bind encoded requests
/// to `theme-state` and this compact interface identity. Successful responses
/// must pass `service_contract::decode_response` before appearance decoding.
/// Generated clients perform these steps automatically.
pub use control_contract::{theme_control_v1, theme_state, theme_state_v2};

const STORAGE_SELECTED_APPEARANCE: &str = "selected_theme";
// Picker values are namespaced separately from catalog names.
const CONFIGURED_SELECTION: &str = "configured:";

use control_contract::theme_control_v1::Selection as ThemeSelection;

impl ThemeSelection {
    fn status_name(&self) -> String {
        match self {
            Self::Configured => "configured".to_string(),
            Self::Preset { name } => name.clone(),
        }
    }

    fn picker_value(&self) -> String {
        match self {
            Self::Configured => CONFIGURED_SELECTION.to_string(),
            Self::Preset { name } => format!("preset:{name}"),
        }
    }

    fn from_picker_value(value: &str) -> Option<Self> {
        if value == CONFIGURED_SELECTION {
            Some(Self::Configured)
        } else {
            value
                .strip_prefix("preset:")
                .filter(|name| !name.trim().is_empty())
                .map(|name| Self::Preset {
                    name: name.to_string(),
                })
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedThemeSelection {
    version: u32,
    #[serde(deserialize_with = "required_preset")]
    preset: Option<String>,
}

fn required_preset<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

fn decode_theme_selection(bytes: &[u8]) -> Result<Option<String>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    if text.trim_start().starts_with('{') {
        let record: PersistedThemeSelection =
            serde_json::from_str(text).map_err(|error| error.to_string())?;
        if record.version != 1 {
            return Err(format!(
                "unsupported theme selection version {}",
                record.version
            ));
        }
        if record
            .preset
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("empty persisted preset name".to_string());
        }
        return Ok(record.preset);
    }
    // Legacy records contain an unversioned, literal preset name.
    if text.trim().is_empty() {
        return Err("empty persisted theme selection".to_string());
    }
    Ok(Some(normalized_theme_name(text)))
}

#[derive(Clone)]
struct LiveTheme {
    snapshot: control_contract::theme_control_v1::Snapshot,
    resolved: ResolvedTheme,
}

struct ThemePreview {
    token: u64,
    owner: String,
    original: LiveTheme,
    displayed: ResolvedTheme,
    owners: BTreeSet<String>,
    expires_at: switchy_time::Instant,
}

/// What a theme body runs with: the host services of the invocation that
/// admitted it (onward calls and storage, attributed to its caller), the
/// attachment it acts for, and the plugin's settings and connection roots,
/// which the activation supplied.
#[derive(Clone)]
struct ThemeHost {
    services: bmux_plugin_sdk::PluginHostServices,
    caller_client_id: Option<switchy_uuid::Uuid>,
    settings: Option<bmux_toml::Value>,
    connection: HostConnectionInfo,
    /// What the invocation shows besides a selection.
    look: looks::Overrides,
}

impl ServiceCaller for ThemeHost {
    fn host_connection(&self) -> Option<&HostConnectionInfo> {
        Some(&self.connection)
    }

    fn call_service_raw(
        &self,
        capability: &str,
        kind: ServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        ServiceCaller::call_service_raw(
            &self.services,
            capability,
            kind,
            interface_id,
            operation,
            payload,
        )
    }

    fn call_service_async(
        &self,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>> {
        ServiceCaller::call_service_async(&self.services, request)
    }

    fn execute_kernel_request(
        &self,
        request: bmux_ipc::Request,
    ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
        ServiceCaller::execute_kernel_request(&self.services, request)
    }
}

impl ThemeHost {
    /// Run synchronous host work (storage, configuration and theme files) on
    /// the host's blocking pool, as the blocking bodies it replaces did.
    async fn blocking<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Result<T, String> {
        let host = self.clone();
        author::blocking(name, move || work(&host))
            .await
            .map_err(|error| error.to_string())
    }

    /// The decoration plugin's caller-bound commands, reached through this
    /// invocation's host services.
    fn decoration(&self) -> bmux_decoration_plugin_api::decoration_commands::v1::Client {
        bmux_decoration_plugin_api::decoration_commands::v1::Client::remote(self.services.clone())
    }

    /// The theme catalog from this host's configuration directories.
    async fn catalog(&self) -> Result<Vec<ThemeCatalogEntry>, String> {
        self.blocking("theme-catalog", |host| packages::catalog(&host.connection))
            .await
    }

    /// Load the catalog and resolve `selection` against it with `settings`
    /// (stored provider settings are synchronous storage reads).
    async fn resolve(
        &self,
        selection: ThemeSelection,
        settings: ThemePluginSettings,
    ) -> Result<(Vec<ThemeCatalogEntry>, ResolvedTheme), String> {
        self.blocking("theme-resolve", move |host| {
            let mut catalog = packages::catalog(&host.connection);
            if let Some(draft) = &host.look.draft {
                looks::apply_draft(host, &mut catalog, draft)?;
            }
            let theme = looks::resolve(host, &catalog, &selection, &settings)?;
            Ok((catalog, theme))
        })
        .await?
    }
}

async fn restore_preview_checkpoint(host: &ThemeHost) -> Result<(), String> {
    host.decoration()
        .restore_view_script_state()
        .await
        .map_err(|error| error.to_string())?
}

/// The submitted form values an `apply-external-form` request carries: the
/// picker's `PromptFormValue`s, JSON encoded.
fn decode_external_form(
    json: &[u8],
) -> Result<BTreeMap<String, bmux_theme_plugin_api::FormValue>, String> {
    if json.len() > 65_536 {
        return Err("settings form exceeds 64 KiB".into());
    }
    serde_json::from_slice::<BTreeMap<String, bmux_plugin_sdk::PromptFormValue>>(json)
        .map(|values| {
            values
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect()
        })
        .map_err(|error| format!("invalid settings form: {error}"))
}

struct DetachTask(bmux_plugin_sdk::rt::JoinHandle<()>);

impl Drop for DetachTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Selection and preview are async locks: a mutation holds them across its
// calls to the decoration plugin, as the blocking bodies held theirs.
#[derive(Default)]
struct ThemeView {
    selection: switchy_async::sync::Mutex<Option<LiveTheme>>,
    preview: std::sync::Arc<switchy_async::sync::Mutex<Option<ThemePreview>>>,
    preview_sequence: std::sync::Arc<switchy_thread::sync::atomic::AtomicU64>,
    recovery_required: std::sync::Arc<switchy_thread::sync::atomic::AtomicBool>,
    refreshed_settings: switchy_thread::sync::Mutex<Option<bmux_toml::Value>>,
    /// The plugin's external settings providers, shared by every view
    /// (`providers` documents their global semantics).
    providers: std::sync::Arc<providers::ExternalProviders>,
}

impl ThemeView {
    /// Apply a settings form submitted for the external provider
    /// `provider_id` of the theme this view displays. The provider's
    /// settings are global: what it answers is stored once for every view
    /// and applies at once to every view displaying it.
    async fn apply_external_form(
        &self,
        host: &ThemeHost,
        revision: u64,
        provider_id: &str,
        json: &[u8],
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let values = decode_external_form(json)?;
        let preview = self.preview.lock().await;
        if preview.is_some() {
            return Err("theme preview is active".into());
        }
        let mut state = self.selection.lock().await;
        let live = state.as_mut().ok_or("read current theme first")?;
        if live.snapshot.revision != revision {
            return Err("stale theme revision".into());
        }
        let next_revision = revision.checked_add(1).ok_or("theme revision exhausted")?;
        let view = host
            .caller_client_id
            .ok_or("settings forms require an attachment")?;
        self.providers
            .apply_form(&host.services, view, &live.resolved, provider_id, values)
            .await?;
        live.snapshot.revision = next_revision;
        let snapshot = live.snapshot.clone();
        drop(state);
        drop(preview);
        Ok(snapshot)
    }

    /// Display `theme` in this view: the theme extensions of `owners`, then
    /// the external settings providers it declares.
    async fn apply_theme(
        &self,
        host: &ThemeHost,
        theme: &ResolvedTheme,
        owners: &[String],
    ) -> Result<(), String> {
        try_apply_theme_extensions(host, theme, owners, &host.connection.config_dir_candidates)
            .await?;
        self.providers
            .sync(&host.services, host.caller_client_id, theme)
            .await
    }

    /// Return the view to `original` after a preview: the decoration
    /// checkpoint taken when the preview began, and the external settings
    /// providers `original` declares.
    async fn restore_preview(
        &self,
        host: &ThemeHost,
        original: &ResolvedTheme,
    ) -> Result<(), String> {
        restore_preview_checkpoint(host).await?;
        self.providers
            .sync(&host.services, host.caller_client_id, original)
            .await
    }

    /// Refuse every operation once a rollback failed.
    fn check_recovery(&self) -> Result<(), String> {
        if self
            .recovery_required
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Err(
                "theme rollback failed; restart or repair the theme owner before further operations"
                    .into(),
            );
        }
        Ok(())
    }

    fn current_settings(&self, host: &ThemeHost) -> Result<ThemePluginSettings, String> {
        let refreshed = self
            .refreshed_settings
            .lock()
            .map_err(|_| "theme settings require recovery")?;
        try_parse_settings(refreshed.as_ref().or(host.settings.as_ref()))
    }

    /// The selection snapshot, resolving the startup selection on first use.
    async fn current(
        &self,
        host: &ThemeHost,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let mut selection = self.selection.lock().await;
        if selection.is_none() {
            let settings = try_parse_settings(host.settings.as_ref())?;
            let (value, resolved) = host
                .blocking("theme-current", move |host| {
                    let catalog = packages::catalog(&host.connection);
                    let active = active_theme_stack(host, &settings, &catalog)
                        .ok_or("theme selection requires recovery")?;
                    let value = ThemeSelection::from_picker_value(&picker_selection_name(&active))
                        .ok_or("invalid startup selection")?;
                    let resolved = looks::resolve(host, &catalog, &value, &settings)?;
                    Ok::<_, String>((value, resolved))
                })
                .await??;
            *selection = Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 0,
                    selection: value,
                },
                resolved,
            });
        }
        selection
            .as_ref()
            .map(|live| live.snapshot.clone())
            .ok_or_else(|| "theme not initialized".into())
    }

    async fn set_component_settings(
        &self,
        host: &ThemeHost,
        revision: u64,
        provider: &str,
        json: &[u8],
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        if json.len() > 65_536 {
            return Err("theme settings exceed 64 KiB".into());
        }
        let preview = self.preview.lock().await;
        if preview.is_some() {
            return Err("theme preview is active".into());
        }
        let mut state = self.selection.lock().await;
        let live = state.as_ref().ok_or("read current theme first")?;
        if live.snapshot.revision != revision {
            return Err("stale theme revision".into());
        }
        if !live
            .resolved
            .settings
            .component_settings
            .contains_key(provider)
        {
            return Err("unknown component settings provider".into());
        }
        let value: serde_json::Value =
            serde_json::from_slice(json).map_err(|error| error.to_string())?;
        if !value.is_object() {
            return Err("theme settings must be an object".into());
        }
        let next_revision = revision.checked_add(1).ok_or("theme revision exhausted")?;
        let mut next = live.clone();
        apply_theme_settings_component_overrides(
            &mut next.resolved,
            &BTreeMap::from([(provider.to_string(), json_settings_to_toml(&value))]),
        );
        let owners: Vec<_> = next.resolved.plugins.keys().cloned().collect();
        let config_dirs = &host.connection.config_dir_candidates;
        if let Err(error) =
            try_apply_theme_extensions(host, &next.resolved, &owners, config_dirs).await
        {
            if try_apply_theme_extensions(host, &live.resolved, &owners, config_dirs)
                .await
                .is_err()
            {
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
            }
            return Err(error);
        }
        next.snapshot.revision = next_revision;
        let snapshot = next.snapshot.clone();
        *state = Some(next);
        drop(state);
        drop(preview);
        Ok(snapshot)
    }

    async fn begin_preview(&self, host: &ThemeHost, revision: u64) -> Result<u64, String> {
        let owner = host
            .caller_client_id
            .ok_or("preview requires an attachment")?
            .to_string();
        let mut preview = self.preview.lock().await;
        if preview.is_some() {
            return Err("another theme preview is active".into());
        }
        let original = self
            .selection
            .lock()
            .await
            .clone()
            .ok_or("read current theme first")?;
        if original.snapshot.revision != revision {
            return Err("stale theme revision".into());
        }
        let token = self
            .preview_sequence
            .try_update(
                switchy_thread::sync::atomic::Ordering::SeqCst,
                switchy_thread::sync::atomic::Ordering::SeqCst,
                |value| value.checked_add(1),
            )
            .map_err(|_| "preview sequence exhausted")?
            + 1;
        let owners = original.resolved.plugins.keys().cloned().collect();
        host.decoration()
            .checkpoint_view_script_state()
            .await
            .map_err(|error| error.to_string())??;
        *preview = Some(ThemePreview {
            token,
            owner,
            displayed: original.resolved.clone(),
            original,
            owners,
            expires_at: switchy_time::Instant::now() + std::time::Duration::from_secs(30),
        });
        drop(preview);
        Ok(token)
    }

    async fn renew_preview(&self, host: &ThemeHost, token: u64) -> Result<(), String> {
        let owner = host
            .caller_client_id
            .ok_or("preview requires attachment")?
            .to_string();
        let mut preview = self.preview.lock().await;
        let active = preview.as_mut().ok_or("no active preview")?;
        if active.owner != owner
            || active.token != token
            || switchy_time::Instant::now() >= active.expires_at
        {
            return Err("stale or foreign preview".into());
        }
        active.expires_at = switchy_time::Instant::now() + std::time::Duration::from_secs(30);
        drop(preview);
        Ok(())
    }

    async fn preview_theme(
        &self,
        host: &ThemeHost,
        token: u64,
        value: &ThemeSelection,
    ) -> Result<(), String> {
        let owner = host
            .caller_client_id
            .ok_or("preview requires an attachment")?
            .to_string();
        let mut preview = self.preview.lock().await;
        let active = preview.as_mut().ok_or("no active preview")?;
        if active.token != token
            || active.owner != owner
            || switchy_time::Instant::now() >= active.expires_at
        {
            return Err("stale or foreign preview".into());
        }
        let settings = self.current_settings(host)?;
        let (_, theme) = host.resolve(value.clone(), settings).await?;
        active.owners.extend(theme.plugins.keys().cloned());
        let owners = active.owners.iter().cloned().collect::<Vec<_>>();
        active.displayed = theme.clone();
        if let Err(error) = self.apply_theme(host, &theme, &owners).await {
            if let Err(restore) = self.restore_preview(host, &active.original.resolved).await {
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
                return Err(format!("{error}; preview recovery failed: {restore}"));
            }
            *preview = None;
            return Err(error);
        }
        drop(preview);
        Ok(())
    }

    async fn confirm_preview(
        &self,
        host: &ThemeHost,
        token: u64,
        value: ThemeSelection,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let owner = host
            .caller_client_id
            .ok_or("preview requires an attachment")?
            .to_string();
        let mut preview = self.preview.lock().await;
        let active = preview.as_ref().ok_or("no active preview")?;
        if active.token != token
            || active.owner != owner
            || switchy_time::Instant::now() >= active.expires_at
        {
            return Err("stale or foreign preview".into());
        }
        // Selection applies all catalog and committed owners. Clear only owners
        // visited during preview that disappeared from both sets.
        let catalog = host.catalog().await?;
        let known: BTreeSet<String> = theme_catalog_plugin_ids(&catalog)
            .into_iter()
            .chain(active.original.resolved.plugins.keys().cloned())
            .collect();
        let removed: Vec<String> = active.owners.difference(&known).cloned().collect();
        let result = match try_apply_theme_extensions(
            host,
            &active.original.resolved,
            &removed,
            &host.connection.config_dir_candidates,
        )
        .await
        {
            Ok(()) => {
                self.select_without_preview(host, active.original.snapshot.revision, value)
                    .await
            }
            Err(error) => Err(error),
        };
        if result.is_ok() {
            let disposal = host
                .decoration()
                .discard_view_script_checkpoint()
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            if let Err(error) = disposal {
                *preview = None;
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
                return Err(format!(
                    "selection committed, but checkpoint disposal requires recovery: {error}"
                ));
            }
        } else if let Err(error) = self.restore_preview(host, &active.original.resolved).await {
            self.recovery_required
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
            return Err(format!(
                "theme confirmation failed and checkpoint restoration requires recovery: {error}"
            ));
        }
        *preview = None;
        drop(preview);
        result
    }

    async fn cancel_preview(&self, host: &ThemeHost, token: u64) -> Result<(), String> {
        let owner = host
            .caller_client_id
            .ok_or("preview requires an attachment")?
            .to_string();
        let mut preview = self.preview.lock().await;
        let active = preview.as_ref().ok_or("no active preview")?;
        if active.token != token || active.owner != owner {
            return Err("stale or foreign preview".into());
        }
        self.restore_preview(host, &active.original.resolved)
            .await
            .inspect_err(|_| {
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
            })?;
        *preview = None;
        drop(preview);
        Ok(())
    }

    async fn refresh_live_theme(
        &self,
        host: &ThemeHost,
        expected_revision: u64,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let preview_guard = self.preview.lock().await;
        if preview_guard.is_some() {
            return Err("theme preview is active".into());
        }
        let result = self.refresh_without_preview(host, expected_revision).await;
        drop(preview_guard);
        result
    }

    async fn refresh_without_preview(
        &self,
        host: &ThemeHost,
        expected_revision: u64,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let mut state = self.selection.lock().await;
        let current = state
            .as_ref()
            .ok_or("read current theme before refreshing")?;
        if current.snapshot.revision != expected_revision {
            return Err("stale theme revision".into());
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or("theme revision exhausted")?;
        let selection = current.snapshot.selection.clone();
        let (settings_value, theme) = host
            .blocking("theme-refresh", move |host| {
                let config_path = host
                    .connection
                    .probe_config_file("bmux.toml")
                    .unwrap_or_else(|| {
                        config_paths_from_connection(&host.connection).config_file()
                    });
                let config =
                    BmuxConfig::load_from_path_with_overrides(&config_path, &process_overrides())
                        .map_err(|error| error.to_string())?;
                let settings_value = config
                    .plugins
                    .settings
                    .get("bmux.theme")
                    .cloned()
                    .unwrap_or_else(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
                let settings: ThemePluginSettings = config
                    .plugins
                    .settings
                    .get("bmux.theme")
                    .cloned()
                    .map(bmux_toml::from_value)
                    .transpose()
                    .map_err(|error| format!("invalid theme settings: {error}"))?
                    .unwrap_or_default();
                let catalog = packages::catalog(&host.connection);
                let theme = looks::resolve(host, &catalog, &selection, &settings)?;
                Ok::<_, String>((settings_value, theme))
            })
            .await??;
        let owners: Vec<String> = current
            .resolved
            .plugins
            .keys()
            .chain(theme.plugins.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Err(error) = self.apply_theme(host, &theme, &owners).await {
            let restored = self.apply_theme(host, &current.resolved, &owners).await;
            restored.map_err(|restore| {
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
                format!("{error}; recovery failed: {restore}")
            })?;
            return Err(error);
        }
        *self
            .refreshed_settings
            .lock()
            .map_err(|_| "theme settings require recovery")? = Some(settings_value);
        let snapshot = control_contract::theme_control_v1::Snapshot {
            revision,
            selection: current.snapshot.selection.clone(),
        };
        *state = Some(LiveTheme {
            snapshot: snapshot.clone(),
            resolved: theme,
        });
        drop(state);
        Ok(snapshot)
    }

    async fn select_live_theme(
        &self,
        host: &ThemeHost,
        expected_revision: u64,
        value: ThemeSelection,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let preview_guard = self.preview.lock().await;
        if preview_guard.is_some() {
            return Err("theme preview is active".into());
        }
        let result = self
            .select_without_preview(host, expected_revision, value)
            .await;
        drop(preview_guard);
        result
    }

    async fn select_without_preview(
        &self,
        host: &ThemeHost,
        expected_revision: u64,
        value: ThemeSelection,
    ) -> Result<control_contract::theme_control_v1::Snapshot, String> {
        let mut state = self.selection.lock().await;
        let current = state
            .as_ref()
            .ok_or("read current theme before selecting")?;
        if current.snapshot.revision != expected_revision {
            return Err("stale theme revision".into());
        }
        let revision = current
            .snapshot
            .revision
            .checked_add(1)
            .ok_or("theme revision exhausted")?;
        let settings = self.current_settings(host)?;
        let (catalog, theme) = host.resolve(value.clone(), settings).await?;
        let owners: Vec<String> = theme_catalog_plugin_ids(&catalog)
            .into_iter()
            .chain(current.resolved.plugins.keys().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Err(error) = self.apply_theme(host, &theme, &owners).await {
            if let Err(restore_error) = self.apply_theme(host, &current.resolved, &owners).await {
                self.recovery_required
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
                return Err(format!("{error}; theme recovery failed: {restore_error}"));
            }
            return Err(error);
        }
        let snapshot = control_contract::theme_control_v1::Snapshot {
            revision,
            selection: value,
        };
        *state = Some(LiveTheme {
            snapshot: snapshot.clone(),
            resolved: theme,
        });
        drop(state);
        Ok(snapshot)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct ThemeConfig {
    name: String,
    /// A few words about it, for the gallery.
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    foreground: Option<String>,
    background: Option<String>,
    cursor: Option<String>,
    selection_background: Option<String>,
    /// The 16 ANSI colors, for panes drawn in the theme's colors.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    palette: Vec<String>,
    border: BorderColors,
    status: StatusColors,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    content_effects: BTreeMap<String, ThemeContentEffect>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    modes: BTreeMap<String, Self>,
    #[serde(rename = "plugins", skip_serializing_if = "BTreeMap::is_empty")]
    plugins: BTreeMap<String, bmux_toml::Value>,
    #[serde(skip_serializing_if = "ThemeSettingsConfig::is_empty")]
    settings: ThemeSettingsConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct BorderColors {
    active: Option<String>,
    inactive: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct StatusColors {
    background: Option<String>,
    foreground: Option<String>,
    active_window: Option<String>,
    mode_indicator: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeContentEffect {
    enabled: Option<bool>,
    scope: Option<RuntimeContentEffectScope>,
    when_bg: Option<RuntimeContentEffectBgPredicate>,
    background_blend: ThemeContentBlend,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeContentBlend {
    color: Option<String>,
    amount: Option<f32>,
    amount_permille: Option<u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeSettingsConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    providers: BTreeMap<String, ThemeSettingsProviderSpec>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    component_settings: BTreeMap<String, ThemeComponentSettingsSpec>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    forms: BTreeMap<String, ThemeSettingsFormSpec>,
}

impl ThemeSettingsConfig {
    fn is_empty(&self) -> bool {
        self.providers.is_empty() && self.component_settings.is_empty() && self.forms.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeComponentSettingsSpec {
    components: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeSettingsFormSpec {
    title: Option<String>,
    section_label: Option<String>,
    width_min: Option<u16>,
    width_max: Option<u16>,
    fields: Vec<ThemeSettingsFormFieldSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeSettingsFormFieldSpec {
    key: String,
    label: String,
    #[serde(rename = "type")]
    field_type: ThemeSettingsFormFieldType,
    default: Option<bmux_toml::Value>,
    min: Option<i64>,
    max: Option<i64>,
    placeholder: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ThemeSettingsFormFieldType {
    Bool,
    #[default]
    Text,
    Integer,
    Number,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ThemeSettingsProviderSpec {
    modal_id: Option<String>,
    storage_key: Option<String>,
    prompt_on_select: Option<bool>,
    /// The provider's settings belong to the plugin serving the
    /// settings-provider protocol (`bmux_theme_plugin_api`), which builds
    /// its form, applies and resets them; otherwise the theme's own
    /// `[settings.forms.<id>]` form edits component settings.
    external: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ThemeSettingsPayload {
    json: Vec<u8>,
}

impl ThemeSettingsPayload {
    fn from_value(value: &serde_json::Value) -> Option<Self> {
        serde_json::to_vec(value).ok().map(|json| Self { json })
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            description: None,
            foreground: None,
            background: None,
            cursor: None,
            selection_background: None,
            palette: Vec::new(),
            border: BorderColors::default(),
            status: StatusColors::default(),
            content_effects: BTreeMap::new(),
            modes: BTreeMap::new(),
            plugins: BTreeMap::new(),
            settings: ThemeSettingsConfig::default(),
        }
    }
}

impl From<&ThemeConfig> for RuntimeAppearancePatch {
    fn from(theme: &ThemeConfig) -> Self {
        Self {
            foreground: theme.foreground.clone(),
            background: theme.background.clone(),
            cursor: theme.cursor.clone(),
            selection_background: theme.selection_background.clone(),
            border: RuntimeBorderAppearancePatch {
                active: theme.border.active.clone(),
                inactive: theme.border.inactive.clone(),
            },
            status: RuntimeStatusAppearancePatch {
                background: theme.status.background.clone(),
                foreground: theme.status.foreground.clone(),
                active_window: theme.status.active_window.clone(),
                mode_indicator: theme.status.mode_indicator.clone(),
            },
            content_effects: theme
                .content_effects
                .iter()
                .map(|(name, effect)| (name.clone(), RuntimeContentEffectPatch::from(effect)))
                .collect(),
        }
    }
}

impl From<&ThemeContentEffect> for RuntimeContentEffectPatch {
    fn from(effect: &ThemeContentEffect) -> Self {
        Self {
            enabled: effect.enabled,
            scope: effect.scope,
            when_bg: effect.when_bg,
            background_blend: RuntimeContentBlendPatch::from(&effect.background_blend),
        }
    }
}

impl From<&ThemeContentBlend> for RuntimeContentBlendPatch {
    fn from(blend: &ThemeContentBlend) -> Self {
        Self {
            color: blend.color.clone(),
            amount_permille: blend
                .amount_permille
                .or_else(|| blend.amount.map(amount_to_permille)),
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Value is clamped to 0..=1000 before casting.
fn amount_to_permille(amount: f32) -> u16 {
    (amount.clamp(0.0, 1.0) * 1000.0).round() as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
enum ThemePersistence {
    #[default]
    DeclaredOnConnect,
    PersistBetweenConnects,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct ThemePluginSettings {
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    themes: Vec<String>,
    #[serde(default)]
    appearance_themes: Vec<String>,
    #[serde(default)]
    component_themes: Vec<String>,
    #[serde(default)]
    persistence: ThemePersistence,
    /// The appearance panel changes its colors at once instead of fading.
    #[serde(default)]
    reduced_motion: bool,
    #[serde(default)]
    components: BTreeMap<String, bmux_toml::Value>,
    #[serde(default)]
    component_targets: BTreeMap<String, bmux_toml::Value>,
    #[serde(default)]
    theme_settings: BTreeMap<String, bmux_toml::Value>,
}

#[derive(Debug, Clone)]
struct ThemeCatalogEntry {
    name: String,
    theme: ThemeConfig,
}

#[derive(Debug, Clone)]
struct ResolvedTheme {
    /// The settings configured (`theme_settings.<id>`) for the external
    /// settings providers this theme declares, which apply while none are
    /// stored (see `providers`).
    configured_provider_settings: BTreeMap<String, ThemeSettingsPayload>,
    appearance: RuntimeAppearance,
    /// The ANSI colors the theme writes; empty when it writes none.
    palette: Vec<String>,
    /// The shaders chosen instead of those the theme and a window's configuration ask for.
    effects: Option<Chosen>,
    plugins: BTreeMap<String, bmux_toml::Value>,
    settings: ThemeSettingsConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveThemeSource {
    Declared,
    DeclaredStack,
    Persisted,
    DefaultFallback,
}

#[derive(Debug, Clone)]
struct ActiveThemeStack {
    stack: Vec<String>,
    source: ActiveThemeSource,
    // Read only by the configured-theme resolution, which tests drive.
    #[cfg_attr(not(test), allow(dead_code))]
    requested_name: Option<String>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
struct ActiveThemeResolution {
    stack: Vec<String>,
    source: ActiveThemeSource,
    requested_name: Option<String>,
    theme: ResolvedTheme,
}

#[derive(Debug, Serialize, Deserialize)]
struct ApplyThemeExtensionArgs {
    toml: String,
    config_dir_candidates: Vec<String>,
}

trait ThemeHostContext: HostRuntimeApi {
    #[cfg(test)]
    fn settings_value(&self) -> Option<&bmux_toml::Value>;

    fn connection_info(&self) -> &HostConnectionInfo;
}

impl ThemeHostContext for NativeLifecycleContext {
    #[cfg(test)]
    fn settings_value(&self) -> Option<&bmux_toml::Value> {
        self.settings.as_ref()
    }

    fn connection_info(&self) -> &HostConnectionInfo {
        &self.connection
    }
}

impl ThemeHostContext for NativeCommandContext {
    #[cfg(test)]
    fn settings_value(&self) -> Option<&bmux_toml::Value> {
        self.settings.as_ref()
    }

    fn connection_info(&self) -> &HostConnectionInfo {
        &self.connection
    }
}

impl ThemeHostContext for ThemeHost {
    #[cfg(test)]
    fn settings_value(&self) -> Option<&bmux_toml::Value> {
        self.settings.as_ref()
    }

    fn connection_info(&self) -> &HostConnectionInfo {
        &self.connection
    }
}

/// Theme control for a command's attachment, through the command's own host
/// services (the attachment the command runs for is its caller).
fn command_control(
    cx: &Call,
    command: &str,
) -> Result<control_contract::theme_control_v1::v1::Client, PluginCommandError> {
    Ok(control_contract::theme_control_v1::v1::Client::remote(
        cx.require_host(command)?.clone(),
    ))
}

async fn refresh_theme(cx: &Call) -> Result<i32, PluginCommandError> {
    let control = command_control(cx, "refresh-theme")?;
    let current = control
        .current()
        .await
        .map_err(|error| PluginCommandError::unavailable(error.message))?;
    control
        .refresh(current.revision)
        .await
        .map_err(|error| PluginCommandError::unavailable(error.message))?
        .map_err(PluginCommandError::unavailable)?;
    Ok(EXIT_OK)
}

async fn pick_theme(
    cx: &Call,
    context: NativeCommandContext,
    ports: Ports,
    pending: PendingRestores,
) -> Result<i32, PluginCommandError> {
    if !bmux_plugin_sdk::rt::runtime_available() {
        return Err(PluginCommandError::unavailable(
            "no tokio runtime available; theme picker requires attach",
        ));
    }
    // The route and everything the picker reads through this command's
    // context are taken now, inside the command's entry (where the host
    // installed the route): the picker outlives the command, whose host
    // route then ends. Gathering reads storage synchronously.
    let (route, inputs) = cx
        .blocking_entered("pick-theme", move || {
            let route =
                bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
                    .map_err(PluginCommandError::unavailable)?;
            let inputs =
                PickerInputs::gather(&context).map_err(PluginCommandError::invalid_arguments)?;
            Ok::<_, PluginCommandError>((route, inputs))
        })
        .await??;
    drop(bmux_plugin_sdk::rt::spawn_named(
        "theme-picker",
        run_theme_picker_with(inputs, PickerTransport::Route(route), ports, pending),
    ));
    Ok(EXIT_OK)
}

/// Report the theme in effect as this command's status message.
async fn show_theme(cx: &Call, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    let current = command_control(cx, "show-theme")?
        .current()
        .await
        .map_err(|error| PluginCommandError::unavailable(error.message))?;
    let name = current.selection.status_name();
    let message = context
        .arguments
        .windows(2)
        .find_map(|pair| (pair[0] == "--note").then(|| pair[1].clone()))
        .map_or_else(
            || format!("theme: {name}"),
            |note| format!("theme: {name} ({note})"),
        );
    if context.invocation_source.is_cli() {
        switchy_process::println!("{message}");
    }
    cx.set_status_message(message);
    Ok(EXIT_OK)
}

/// Ask the attach to show the theme now in effect, as its own command: the
/// picker's command has returned and has no outcome left to record into.
fn report_theme_in_effect(actions: &ActionDispatchPort, note: Option<&str>) {
    let action = note.map_or_else(
        || "plugin:bmux.theme:show-theme".to_string(),
        |note| format!("plugin:bmux.theme:show-theme --note \"{note}\""),
    );
    if let Err(error) = actions.dispatch(action) {
        warn!(%error, "theme picker result could not be reported");
    }
}

#[cfg(test)]
async fn apply_configured_theme_extensions(context: &ThemeHost) {
    let Some(active) = configured_theme(context) else {
        warn!("no active theme resolved for startup extension apply");
        return;
    };
    let catalog = packages::catalog(&context.connection);
    let all_plugin_ids = theme_catalog_plugin_ids(&catalog);
    info!(
        source = ?active.source,
        requested_name = active.requested_name.as_deref().unwrap_or(""),
        stack = ?active.stack,
        extension_plugin_count = all_plugin_ids.len(),
        "applying theme extension settings",
    );
    if let Err(error) = try_apply_theme_extensions(
        context,
        &active.theme,
        &all_plugin_ids,
        &context.connection.config_dir_candidates,
    )
    .await
    {
        warn!(%error, "startup theme failed; retaining previous appearance");
        return;
    }
    log_active_theme(context, &active);
}

#[cfg(test)]
fn active_runtime_appearance(
    context: &(impl ThemeHostContext + ?Sized),
) -> Option<RuntimeAppearance> {
    configured_theme(context).map(|active| active.theme.appearance)
}

#[cfg(test)]
fn active_runtime_appearance_for_cwd(
    context: &(impl ThemeHostContext + ?Sized),
    cwd: &str,
) -> Option<RuntimeAppearance> {
    active_runtime_appearance_for_scope(context, ConfigScopeTarget::with_cwd("pane", cwd))
}

#[cfg(test)]
fn active_runtime_appearance_for_scope(
    context: &(impl ThemeHostContext + ?Sized),
    target: ConfigScopeTarget,
) -> Option<RuntimeAppearance> {
    let scoped_settings = scoped_theme_settings_for_target(context, target).ok()?;
    configured_theme_with_settings(context, &scoped_settings).map(|active| active.theme.appearance)
}

#[cfg(test)]
fn configured_theme(context: &(impl ThemeHostContext + ?Sized)) -> Option<ActiveThemeResolution> {
    let settings = match try_parse_settings(context.settings_value()) {
        Ok(settings) => settings,
        Err(error) => {
            warn!(%error, "theme configuration requires recovery");
            return None;
        }
    };
    let active = configured_theme_with_settings(context, &settings)?;
    log_active_theme(context, &active);
    Some(active)
}

#[cfg(test)]
fn configured_theme_with_settings(
    context: &(impl ThemeHostContext + ?Sized),
    settings: &ThemePluginSettings,
) -> Option<ActiveThemeResolution> {
    let catalog = packages::catalog(context.connection_info());
    info!(
        data_dir = %context.connection_info().data_dir,
        catalog_count = catalog.len(),
        configured_theme = settings.theme.as_deref().unwrap_or(""),
        configured_stack = ?settings.themes,
        persistence = ?settings.persistence,
        "theme settings parsed",
    );
    let active = active_theme_stack(context, settings, &catalog)?;
    let theme = if active.source == ActiveThemeSource::Persisted {
        resolve_live_selection(
            context,
            &catalog,
            &ThemeSelection::Preset {
                name: active.requested_name.clone()?,
            },
            settings,
        )
        .inspect_err(|error| warn!(%error, "persisted theme settings require recovery"))
        .ok()?
    } else {
        resolve_theme_stack_with_settings(&catalog, &active.stack, settings)?
    };
    Some(ActiveThemeResolution {
        stack: active.stack,
        source: active.source,
        requested_name: active.requested_name,
        theme,
    })
}

#[cfg(test)]
fn log_active_theme(context: &(impl ThemeHostContext + ?Sized), active: &ActiveThemeResolution) {
    info!(
        data_dir = %context.connection_info().data_dir,
        config_dirs = ?context.connection_info().config_dir_candidate_paths(),
        source = ?active.source,
        requested_name = active.requested_name.as_deref().unwrap_or(""),
        stack = ?active.stack,
        "active theme resolved",
    );
}

fn picker_active_name(stack: &[String]) -> String {
    stack
        .iter()
        .find(|name| name.as_str() != "mode-aware")
        .cloned()
        .unwrap_or_else(|| "default".to_string())
}

fn picker_selection_name(active: &ActiveThemeStack) -> String {
    if active.source == ActiveThemeSource::Persisted {
        ThemeSelection::Preset {
            name: picker_active_name(&active.stack),
        }
        .picker_value()
    } else {
        CONFIGURED_SELECTION.to_string()
    }
}

fn picker_request(
    options: Vec<bmux_plugin_sdk::PromptOption>,
    index: usize,
) -> bmux_plugin_sdk::PromptRequest {
    bmux_plugin_sdk::PromptRequest::single_select("Select Theme", options)
        .message("Move to preview live. Enter applies. Esc restores previous theme.")
        .single_default_index(index)
        .single_live_preview(true)
        .policy(bmux_plugin_sdk::PromptPolicy::RejectIfBusy)
        .width_range(48, 96)
}

/// How a picker reaches theme control. Production pickers hold only the
/// issuing command's captured async route; tests drive a command context.
#[derive(Clone)]
enum PickerTransport {
    Route(bmux_plugin::AsyncServiceClient),
    #[cfg(test)]
    Context(Box<NativeCommandContext>),
}

/// What the picker needs from its command, gathered while that command runs.
struct PickerInputs {
    settings: ThemePluginSettings,
    catalog: Vec<ThemeCatalogEntry>,
    /// Persisted settings-provider payloads keyed by provider storage key.
    persisted: BTreeMap<String, ThemeSettingsPayload>,
}

impl PickerInputs {
    fn gather(context: &NativeCommandContext) -> Result<Self, String> {
        let settings = try_parse_settings(context.settings.as_ref())?;
        let catalog = packages::catalog(&context.connection);
        let mut persisted = BTreeMap::new();
        let selections =
            std::iter::once(CONFIGURED_SELECTION.to_string()).chain(catalog.iter().map(|entry| {
                ThemeSelection::Preset {
                    name: entry.name.clone(),
                }
                .picker_value()
            }));
        for selection in selections {
            let Some(theme) = resolve_picker_value(&catalog, &selection, &settings) else {
                continue;
            };
            for (provider_id, provider) in &theme.settings.providers {
                let key = provider_storage_key(provider_id, provider);
                if persisted.contains_key(&key) {
                    continue;
                }
                if let Some(payload) = read_persisted_theme_settings(context, provider_id, provider)
                {
                    persisted.insert(key, payload);
                }
            }
        }
        Ok(Self {
            settings,
            catalog,
            persisted,
        })
    }

    fn persisted_for(
        &self,
        provider_id: &str,
        provider: &ThemeSettingsProviderSpec,
    ) -> Option<ThemeSettingsPayload> {
        self.persisted
            .get(&provider_storage_key(provider_id, provider))
            .cloned()
    }
}

struct PickerControl {
    transport: PickerTransport,
}

impl bmux_plugin_sdk::TypedDispatchClient for PickerControl {
    fn requires_service_contracts(&self) -> bool {
        true
    }

    async fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, bmux_plugin_sdk::TypedDispatchClientError> {
        match &mut self.transport {
            PickerTransport::Route(route) => {
                route
                    .invoke_service_raw(capability, kind, interface_id, operation, payload)
                    .await
            }
            #[cfg(test)]
            PickerTransport::Context(context) => {
                bmux_plugin::ServiceCallerDispatchClient::new(context.as_ref())
                    .invoke_service_raw(capability, kind, interface_id, operation, payload)
                    .await
            }
        }
    }
}

/// Previews whose picker ended without restoring them (its task was aborted
/// or dropped), each with the picker's transport: the issuing command's
/// captured route, which the kept instance retains until it is torn down.
///
/// Whichever runs first restores an entry, exactly once: the cleanup task
/// the dropped picker spawns, or the kept instance's deactivation, which
/// runs when the instance is torn down while its attachment stays connected
/// and can no longer spawn work.
#[derive(Clone, Default)]
pub(crate) struct PendingRestores(
    std::sync::Arc<switchy_thread::sync::Mutex<BTreeMap<u64, PickerTransport>>>,
);

impl PendingRestores {
    fn add(&self, token: u64, transport: PickerTransport) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token, transport);
    }

    fn take(&self, token: u64) -> Option<PickerTransport> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token)
    }

    fn take_all(&self) -> Vec<(u64, PickerTransport)> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_iter()
        .collect()
    }

    async fn restore(token: u64, transport: PickerTransport) {
        let mut control = PickerControl { transport };
        let result =
            control_contract::theme_control_v1::client::cancel_preview(&mut control, token).await;
        if !matches!(result, Ok(Ok(()))) {
            warn!(?result, "cancelled picker preview requires recovery");
        }
    }

    /// Restore every preview still pending, through its picker's route.
    pub(crate) async fn restore_all(&self) {
        for (token, transport) in self.take_all() {
            Self::restore(token, transport).await;
        }
    }
}

struct PickerPreviewGuard {
    transport: PickerTransport,
    token: Option<u64>,
    pending: PendingRestores,
}

impl Drop for PickerPreviewGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            // Recorded first: if the cleanup task below cannot run (the kept
            // instance is being torn down), its deactivation restores it.
            self.pending.add(token, self.transport.clone());
            if !bmux_plugin_sdk::rt::runtime_available() {
                return;
            }
            let pending = self.pending.clone();
            drop(bmux_plugin_sdk::rt::spawn_named(
                "theme-picker-cleanup",
                async move {
                    if let Some(transport) = pending.take(token) {
                        PendingRestores::restore(token, transport).await;
                    }
                },
            ));
        }
    }
}

async fn cancel_picker_preview(control: &mut PickerControl, token: u64) -> bool {
    let cleanup = control_contract::theme_control_v1::client::cancel_preview(control, token).await;
    let restored = matches!(cleanup, Ok(Ok(())));
    if !restored {
        warn!(?cleanup, "theme restoration failed");
    }
    restored
}

fn report_picker_error(prompt: &PromptPort, message: String) {
    warn!(%message, "theme selection failed");
    let request = bmux_plugin_sdk::PromptRequest::confirm("Theme could not be applied")
        .message(message)
        .confirm_labels("OK", "Close")
        .policy(bmux_plugin_sdk::PromptPolicy::Enqueue);
    if let Err(error) = prompt.submit(request) {
        warn!(%error, "could not display theme error");
    }
}

async fn confirm_picker_selection(
    prompt: &PromptPort,
    control: &mut PickerControl,
    token: Option<u64>,
    revision: u64,
    selection: ThemeSelection,
) -> bool {
    let result = if let Some(token) = token {
        control_contract::theme_control_v1::client::confirm_preview(control, token, selection).await
    } else {
        control_contract::theme_control_v1::client::select(control, revision, selection).await
    };
    if !matches!(result, Ok(Ok(_))) {
        report_picker_error(prompt, format!("Confirmation failed: {result:?}"));
        return false;
    }
    true
}

#[cfg(test)]
async fn run_theme_picker(context: NativeCommandContext, ports: Ports) {
    let Ok(inputs) = PickerInputs::gather(&context)
        .inspect_err(|error| warn!(%error, "cannot open theme picker"))
    else {
        return;
    };
    run_theme_picker_with(
        inputs,
        PickerTransport::Context(Box::new(context)),
        ports,
        PendingRestores::default(),
    )
    .await;
}

#[allow(clippy::too_many_lines)] // One prompt transaction: preview, renew, settle.
async fn run_theme_picker_with(
    inputs: PickerInputs,
    transport: PickerTransport,
    (prompt, actions): Ports,
    pending: PendingRestores,
) {
    let settings = &inputs.settings;
    let catalog = &inputs.catalog;

    let mut control = PickerControl {
        transport: transport.clone(),
    };
    let current = match control_contract::theme_control_v1::client::current(&mut control).await {
        Ok(current) => current,
        Err(error) => {
            warn!(%error, "theme control unavailable");
            return;
        }
    };
    let active_name = current.selection.picker_value();

    let request = picker_request(
        picker_options(catalog, settings, &active_name),
        selected_index(catalog, &active_name),
    );

    let (event_tx, mut event_rx) = switchy_async::sync::mpsc::channel(64);
    let mut response_rx = match prompt.submit_with_events(request, Some(event_tx)) {
        Ok(response_rx) => response_rx,
        Err(error) => {
            warn!(%error, "theme picker prompt unavailable");
            return;
        }
    };

    let mut preview_guard = PickerPreviewGuard {
        transport,
        token: None,
        pending,
    };
    let mut preview_token = None;
    let mut heartbeat = bmux_plugin_sdk::rt::time::interval(std::time::Duration::from_secs(5));
    let mut events_open = true;
    let selected_name = loop {
        switchy_async::select! {
            // Events come first: the host emits every selection change
            // before it responds, so draining queued events before reading
            // the response handles them in host order. A navigation key and
            // Esc handled in one host pass would otherwise race, and the
            // response would discard the selection the user saw.
            biased;
            event = event_rx.recv(), if events_open => {
                let Some(event) = event else {
                    events_open = false;
                    continue;
                };
                if let PromptEvent::SelectionChanged { value, .. } = event
                    && let Some(selection) = ThemeSelection::from_picker_value(&value)
                {
                    if preview_token.is_none() {
                        match control_contract::theme_control_v1::client::begin_preview(&mut control, current.revision).await {
                            Ok(Ok(token)) => { preview_token = Some(token); preview_guard.token = Some(token); },
                            error => { warn!(?error, "cannot begin theme preview"); break None; }
                        }
                    }
                    let token = preview_token.expect("preview acquired");
                    let result = control_contract::theme_control_v1::client::preview(&mut control, token, selection).await;
                    if !matches!(result, Ok(Ok(()))) {
                        report_picker_error(&prompt, format!("Preview failed: {result:?}"));
                        break None;
                    }
                }
            }
            response = &mut response_rx => {
                break match response {
                    Ok(PromptResponse::Submitted(PromptValue::Single(name))) => Some(name),
                    Ok(PromptResponse::Cancelled | PromptResponse::RejectedBusy | PromptResponse::Submitted(_)) | Err(_) => None,
                };
            }
            _ = heartbeat.tick() => {
                if let Some(token) = preview_token
                    && !matches!(control_contract::theme_control_v1::client::renew_preview(&mut control, token).await, Ok(Ok(()))) {
                    break None;
                }
            }
        }
    };

    if let Some(name) = selected_name
        && let Some(theme) = resolve_picker_value(catalog, &name, settings)
    {
        let selection = ThemeSelection::from_picker_value(&name).expect("resolved picker value");
        if !confirm_picker_selection(
            &prompt,
            &mut control,
            preview_token,
            current.revision,
            selection,
        )
        .await
        {
            if let Some(token) = preview_token {
                cancel_picker_preview(&mut control, token).await;
                preview_guard.token = None;
            }
            return;
        }
        preview_guard.token = None;
        report_theme_in_effect(&actions, None);
        if name != CONFIGURED_SELECTION {
            configure_theme_settings_providers(&prompt, &inputs, &theme, settings, &mut control)
                .await;
        }
        info!(theme = %name, persistence = ?settings.persistence, "theme selected");
        return;
    }

    if let Some(token) = preview_token {
        preview_guard.token = None;
        if cancel_picker_preview(&mut control, token).await {
            report_theme_in_effect(&actions, Some("preview restored"));
        }
    }
}

async fn configure_theme_settings_providers(
    prompt: &PromptPort,
    inputs: &PickerInputs,
    theme: &ResolvedTheme,
    settings: &ThemePluginSettings,
    control: &mut PickerControl,
) {
    for (provider_id, provider) in &theme.settings.providers {
        if !provider.prompt_on_select.unwrap_or(false) {
            continue;
        }
        configure_theme_settings_provider(
            prompt,
            inputs,
            theme,
            provider_id,
            provider,
            settings,
            control,
        )
        .await;
    }
}

/// Hand a submitted form to the external provider `provider_id` through
/// theme control, which stores and applies what the provider answers.
async fn submit_external_settings(
    prompt: &PromptPort,
    control: &mut PickerControl,
    revision: u64,
    provider_id: &str,
    values: &BTreeMap<String, bmux_plugin_sdk::PromptFormValue>,
) {
    let json = match serde_json::to_vec(values) {
        Ok(json) => json,
        Err(error) => {
            report_picker_error(prompt, format!("Settings could not be encoded: {error}"));
            return;
        }
    };
    let result = control_contract::theme_control_v1::client::apply_external_form(
        control,
        revision,
        provider_id.to_string(),
        json,
    )
    .await;
    if !matches!(result, Ok(Ok(_))) {
        report_picker_error(prompt, format!("Settings were not applied: {result:?}"));
    }
}

async fn configure_theme_settings_provider(
    prompt: &PromptPort,
    inputs: &PickerInputs,
    theme: &ResolvedTheme,
    provider_id: &str,
    provider: &ThemeSettingsProviderSpec,
    settings: &ThemePluginSettings,
    control: &mut PickerControl,
) {
    let Ok(snapshot) = control_contract::theme_control_v1::client::current(control)
        .await
        .inspect_err(|error| warn!(%error, "cannot read settings revision"))
    else {
        return;
    };
    let revision = snapshot.revision;
    let external = providers::is_external(theme, provider_id, provider);
    let defaults = effective_theme_settings_payload(
        inputs.persisted_for(provider_id, provider),
        theme,
        provider_id,
        settings,
    );
    // A theme form edits component settings; a provider with neither has
    // nothing its settings could apply to.
    let component_form = theme
        .settings
        .forms
        .get(provider_id)
        .filter(|_| theme.settings.component_settings.contains_key(provider_id));
    let request = if external {
        match build_external_settings_form(control, &defaults).await {
            Ok(request) => request,
            Err(error) => {
                report_picker_error(prompt, format!("Settings form unavailable: {error}"));
                return;
            }
        }
    } else if let Some(form) = component_form {
        build_builtin_theme_settings_form(provider_id, form, &defaults)
    } else {
        return;
    };
    let request = request
        .owner_plugin_id("bmux.theme")
        .modal_id(
            provider
                .modal_id
                .clone()
                .unwrap_or_else(|| format!("theme-settings-{provider_id}")),
        )
        .policy(bmux_plugin_sdk::PromptPolicy::Enqueue);
    let response = match prompt.request(request).await {
        Ok(response) => response,
        Err(error) => {
            warn!(%error, provider_id, "failed opening theme settings form");
            return;
        }
    };
    let PromptResponse::Submitted(PromptValue::Form(values)) = response else {
        return;
    };
    if external {
        submit_external_settings(prompt, control, revision, provider_id, &values).await;
        return;
    }
    let Some(form) = component_form else {
        return;
    };
    let settings_payload = builtin_theme_settings_payload_from_form(form, &values);
    let result = control_contract::theme_control_v1::client::set_component_settings(
        control,
        revision,
        provider_id.to_string(),
        settings_payload.json,
    )
    .await;
    if !matches!(result, Ok(Ok(_))) {
        report_picker_error(prompt, format!("Settings were not applied: {result:?}"));
    }
}

/// The external provider's settings form, filled from `defaults`.
async fn build_external_settings_form(
    control: &mut PickerControl,
    defaults: &ThemeSettingsPayload,
) -> Result<bmux_plugin_sdk::PromptRequest, String> {
    let form = bmux_theme_plugin_api::theme_settings_form::client::build_form(
        control,
        defaults.json.clone(),
    )
    .await
    .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::PromptRequest::try_from(form).map_err(|error| error.to_string())
}

fn effective_theme_settings_payload(
    persisted: Option<ThemeSettingsPayload>,
    theme: &ResolvedTheme,
    provider_id: &str,
    settings: &ThemePluginSettings,
) -> ThemeSettingsPayload {
    let base = if theme.settings.component_settings.contains_key(provider_id) {
        component_theme_settings_defaults(theme, provider_id)
    } else {
        ThemeSettingsPayload { json: Vec::new() }
    };
    let overlay = effective_theme_settings_overrides(persisted, provider_id, settings);
    merge_theme_settings_payloads(&base, &overlay)
}

fn effective_theme_settings_overrides(
    persisted: Option<ThemeSettingsPayload>,
    provider_id: &str,
    settings: &ThemePluginSettings,
) -> ThemeSettingsPayload {
    if let Some(persisted) = persisted {
        return persisted;
    }
    if let Some(configured) = settings.theme_settings.get(provider_id)
        && let Ok(value) = serde_json::to_value(configured)
        && let Some(payload) = ThemeSettingsPayload::from_value(&value)
    {
        return payload;
    }
    ThemeSettingsPayload { json: Vec::new() }
}

fn merge_theme_settings_payloads(
    base: &ThemeSettingsPayload,
    overlay: &ThemeSettingsPayload,
) -> ThemeSettingsPayload {
    let base_value = payload_to_json_value(base);
    let overlay_value = payload_to_json_value(overlay);
    let merged = match (base_value, overlay_value) {
        (serde_json::Value::Object(mut base), serde_json::Value::Object(overlay)) => {
            for (key, value) in overlay {
                base.insert(key, value);
            }
            serde_json::Value::Object(base)
        }
        (_, serde_json::Value::Object(overlay)) if overlay.is_empty() => {
            payload_to_json_value(base)
        }
        (_, overlay) => overlay,
    };
    ThemeSettingsPayload::from_value(&merged).unwrap_or(ThemeSettingsPayload { json: Vec::new() })
}

fn component_theme_settings_defaults(
    theme: &ResolvedTheme,
    provider_id: &str,
) -> ThemeSettingsPayload {
    let mut defaults = serde_json::Map::new();
    let Some(spec) = theme.settings.component_settings.get(provider_id) else {
        return ThemeSettingsPayload { json: Vec::new() };
    };
    let Some(components) = theme
        .plugins
        .get("bmux.decoration")
        .and_then(bmux_toml::Value::as_table)
        .and_then(|extension| extension.get("components"))
        .and_then(bmux_toml::Value::as_table)
    else {
        return ThemeSettingsPayload { json: Vec::new() };
    };
    for component_id in &spec.components {
        let Some(settings) = components
            .get(component_id)
            .and_then(bmux_toml::Value::as_table)
            .and_then(|component| component.get("settings"))
            .and_then(bmux_toml::Value::as_table)
        else {
            continue;
        };
        for (key, value) in settings {
            defaults
                .entry(key.clone())
                .or_insert_with(|| toml_to_json_value(value));
        }
    }
    ThemeSettingsPayload::from_value(&serde_json::Value::Object(defaults))
        .unwrap_or(ThemeSettingsPayload { json: Vec::new() })
}

fn read_persisted_theme_settings(
    context: &(impl ServiceCaller + ?Sized),
    provider_id: &str,
    provider: &ThemeSettingsProviderSpec,
) -> Option<ThemeSettingsPayload> {
    let key = provider_storage_key(provider_id, provider);
    let request = StorageGetRequest::new(storage_key_from_string(&key));
    let response = context.storage_get(&request).ok()?;
    response.value.map(|json| ThemeSettingsPayload { json })
}

fn payload_to_json_value(payload: &ThemeSettingsPayload) -> serde_json::Value {
    if payload.json.is_empty() {
        return serde_json::Value::Object(serde_json::Map::new());
    }
    serde_json::from_slice(&payload.json)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()))
}

fn build_builtin_theme_settings_form(
    provider_id: &str,
    form: &ThemeSettingsFormSpec,
    defaults: &ThemeSettingsPayload,
) -> bmux_plugin_sdk::PromptRequest {
    let defaults = payload_to_json_value(defaults);
    let fields = form
        .fields
        .iter()
        .map(|field| builtin_theme_settings_form_field(field, &defaults))
        .collect();
    let title = form
        .title
        .clone()
        .unwrap_or_else(|| format!("{provider_id} Settings"));
    let section_label = form.section_label.clone().unwrap_or_else(|| title.clone());
    let mut request = bmux_plugin_sdk::PromptRequest::form(
        title,
        vec![bmux_plugin_sdk::PromptFormSection::new(
            provider_id,
            section_label,
            fields,
        )],
    );
    if let (Some(min), Some(max)) = (form.width_min, form.width_max) {
        request = request.width_range(min, max);
    }
    request
}

fn builtin_theme_settings_form_field(
    field: &ThemeSettingsFormFieldSpec,
    defaults: &serde_json::Value,
) -> bmux_plugin_sdk::PromptFormField {
    let default = defaults
        .get(&field.key)
        .map(json_to_toml_value)
        .or_else(|| field.default.clone());
    let kind = match field.field_type {
        ThemeSettingsFormFieldType::Bool => bmux_plugin_sdk::PromptFormFieldKind::Bool {
            default: default
                .as_ref()
                .and_then(toml_value_as_bool)
                .unwrap_or(false),
        },
        ThemeSettingsFormFieldType::Text => bmux_plugin_sdk::PromptFormFieldKind::Text {
            initial_value: default.as_ref().map_or_default(component_setting_string),
            placeholder: field.placeholder.clone(),
            validation: None,
        },
        ThemeSettingsFormFieldType::Integer => bmux_plugin_sdk::PromptFormFieldKind::Integer {
            initial_value: default
                .as_ref()
                .and_then(toml_value_as_integer)
                .unwrap_or(0),
            min: field.min,
            max: field.max,
        },
        ThemeSettingsFormFieldType::Number => bmux_plugin_sdk::PromptFormFieldKind::Number {
            initial_value: default.as_ref().map_or_default(component_setting_string),
            min: field.min.map(|value| value.to_string()),
            max: field.max.map(|value| value.to_string()),
        },
    };
    bmux_plugin_sdk::PromptFormField::new(field.key.clone(), field.label.clone(), kind)
}

fn json_to_toml_value(value: &serde_json::Value) -> bmux_toml::Value {
    match value {
        serde_json::Value::Bool(value) => bmux_toml::Value::Boolean(*value),
        serde_json::Value::Number(value) => value.as_i64().map_or_else(
            || bmux_toml::Value::String(value.to_string()),
            bmux_toml::Value::Integer,
        ),
        serde_json::Value::String(value) => bmux_toml::Value::String(value.clone()),
        other => bmux_toml::Value::String(other.to_string()),
    }
}

fn toml_to_json_value(value: &bmux_toml::Value) -> serde_json::Value {
    match value {
        bmux_toml::Value::Boolean(value) => serde_json::Value::Bool(*value),
        bmux_toml::Value::Integer(value) => serde_json::Value::Number((*value).into()),
        bmux_toml::Value::Float(value) => serde_json::Number::from_f64(*value).map_or_else(
            || serde_json::Value::String(value.to_string()),
            serde_json::Value::Number,
        ),
        bmux_toml::Value::String(value) => serde_json::Value::String(value.clone()),
        bmux_toml::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(toml_to_json_value).collect())
        }
        bmux_toml::Value::Table(values) => serde_json::Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), toml_to_json_value(value)))
                .collect(),
        ),
        bmux_toml::Value::Datetime(value) => serde_json::Value::String(value.to_string()),
    }
}

/// Decoration component settings are string maps, so a theme's declared
/// component defaults reach integer fields as strings such as `"115"`.
fn toml_value_as_integer(value: &bmux_toml::Value) -> Option<i64> {
    match value {
        bmux_toml::Value::Integer(value) => Some(*value),
        bmux_toml::Value::String(value) => value.trim().parse().ok(),
        _ => None,
    }
}

fn toml_value_as_bool(value: &bmux_toml::Value) -> Option<bool> {
    match value {
        bmux_toml::Value::Boolean(value) => Some(*value),
        bmux_toml::Value::String(value) if value.eq_ignore_ascii_case("true") => Some(true),
        bmux_toml::Value::String(value) if value.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

fn builtin_theme_settings_payload_from_form(
    form: &ThemeSettingsFormSpec,
    values: &BTreeMap<String, bmux_plugin_sdk::PromptFormValue>,
) -> ThemeSettingsPayload {
    let mut json = serde_json::Map::new();
    for field in &form.fields {
        if let Some(value) = values.get(&field.key) {
            json.insert(field.key.clone(), prompt_value_to_json(value));
        }
    }
    ThemeSettingsPayload::from_value(&serde_json::Value::Object(json))
        .unwrap_or_else(|| ThemeSettingsPayload { json: Vec::new() })
}

fn prompt_value_to_json(value: &bmux_plugin_sdk::PromptFormValue) -> serde_json::Value {
    match value {
        bmux_plugin_sdk::PromptFormValue::Bool(value) => serde_json::Value::Bool(*value),
        bmux_plugin_sdk::PromptFormValue::Text(value)
        | bmux_plugin_sdk::PromptFormValue::Number(value)
        | bmux_plugin_sdk::PromptFormValue::Single(value) => {
            serde_json::Value::String(value.clone())
        }
        bmux_plugin_sdk::PromptFormValue::Integer(value) => {
            serde_json::Value::Number((*value).into())
        }
        bmux_plugin_sdk::PromptFormValue::Multi(values) => serde_json::Value::Array(
            values
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        ),
    }
}

fn json_settings_to_toml(value: &serde_json::Value) -> bmux_toml::Value {
    match value {
        serde_json::Value::Object(map) => bmux_toml::Value::Table(
            map.iter()
                .map(|(key, value)| (key.clone(), json_to_toml_value(value)))
                .collect(),
        ),
        value => json_to_toml_value(value),
    }
}

fn provider_storage_key(provider_id: &str, provider: &ThemeSettingsProviderSpec) -> String {
    provider
        .storage_key
        .clone()
        .unwrap_or_else(|| format!("theme_settings.{provider_id}"))
}

fn storage_key_from_string(key: &str) -> StorageKey {
    StorageKey::new(key).unwrap_or_else(|_| bmux_plugin_sdk::storage_key!("theme_settings.invalid"))
}

fn try_parse_settings(settings: Option<&bmux_toml::Value>) -> Result<ThemePluginSettings, String> {
    settings
        .cloned()
        .map(bmux_toml::from_value)
        .transpose()
        .map_err(|error| format!("invalid theme settings: {error}"))
        .map(Option::unwrap_or_default)
}

/// What the process was started with in place of its configuration files.
fn process_overrides() -> ConfigLoadOverrides {
    #[cfg(test)]
    let _others = tests::ProcessOverrides::read();
    ConfigLoadOverrides::for_process()
}

fn scoped_theme_settings_for_target(
    context: &(impl ThemeHostContext + ?Sized),
    target: ConfigScopeTarget,
) -> Result<ThemePluginSettings, String> {
    let connection = context.connection_info();
    let path = connection
        .probe_config_file("bmux.toml")
        .unwrap_or_else(|| config_paths_from_connection(connection).config_file());
    let request = ScopedConfigLoadRequest::new(target).with_local_denied_keys(local_denied_keys());
    let config =
        BmuxConfig::load_from_path_for_scope_with_overrides(&path, &process_overrides(), &request)
            .map_err(|error| error.to_string())?;
    try_parse_settings(config.plugins.settings.get("bmux.theme"))
}

/// Theme settings a project's `bmux.toml` (a local, ancestor document) may not
/// set. It still selects themes, stacks, component targets, ordering and
/// component settings; code (decoration scripts and their grants), visual
/// adapters, settings-provider payloads and persistence stay with the user's
/// own configuration.
const LOCAL_DENIED_THEME_KEYS: &[&[&str]] = &[
    &["persistence"],
    &["theme_settings"],
    &["components", "*", "script"],
    &["components", "*", "script-access"],
    &["components", "*", "script_access"],
    &["components", "*", "script-instance"],
    &["components", "*", "script_instance"],
    &["components", "*", "entrypoint"],
    &["components", "*", "visual-adapters"],
    &["components", "*", "visual_adapters"],
];

fn local_denied_keys() -> Vec<Vec<String>> {
    LOCAL_DENIED_THEME_KEYS
        .iter()
        .map(|path| {
            ["plugins", "settings", "bmux.theme"]
                .iter()
                .chain(path.iter())
                .map(|segment| (*segment).to_owned())
                .collect()
        })
        .collect()
}

fn config_paths_from_connection(connection: &HostConnectionInfo) -> bmux_config::ConfigPaths {
    bmux_config::ConfigPaths::new(
        Path::new(&connection.config_dir).to_path_buf(),
        Path::new(&connection.runtime_dir).to_path_buf(),
        Path::new(&connection.data_dir).to_path_buf(),
        Path::new(&connection.state_dir).to_path_buf(),
    )
}

fn declared_theme_name(settings: &ThemePluginSettings) -> String {
    settings
        .theme
        .as_deref()
        .map_or_else(|| "default".to_string(), normalized_theme_name)
}

fn declared_theme_stack(settings: &ThemePluginSettings) -> Vec<String> {
    if !settings.themes.is_empty() {
        return settings
            .themes
            .iter()
            .map(|name| normalized_theme_name(name))
            .collect();
    }
    base_theme_stack(&declared_theme_name(settings))
}

fn base_theme_stack(name: &str) -> Vec<String> {
    let base = normalized_theme_name(name);
    if base == "mode-aware" {
        vec![base]
    } else {
        vec![base, "mode-aware".to_string()]
    }
}

fn active_theme_stack(
    context: &(impl ThemeHostContext + ?Sized),
    settings: &ThemePluginSettings,
    catalog: &[ThemeCatalogEntry],
) -> Option<ActiveThemeStack> {
    let persisted = if matches!(
        settings.persistence,
        ThemePersistence::PersistBetweenConnects
    ) {
        match read_persisted_theme_name(context) {
            Ok(selection) => selection,
            Err(error) => {
                warn!(%error, "theme selection requires recovery");
                return None;
            }
        }
    } else {
        None
    };
    if let Some(name) = persisted {
        if theme_by_name(catalog, &name).is_some() {
            info!(theme = %name, "using persisted theme selection");
            let stack = filter_existing_theme_names(catalog, base_theme_stack(&name));
            return Some(ActiveThemeStack {
                stack,
                source: ActiveThemeSource::Persisted,
                requested_name: Some(name),
            });
        }
        warn!(theme = %name, "persisted theme no longer exists in catalog; falling back to declared theme");
    }
    Some(active_stack_from_requested(
        catalog,
        declared_theme_stack(settings),
        if settings.themes.is_empty() {
            ActiveThemeSource::Declared
        } else {
            ActiveThemeSource::DeclaredStack
        },
        settings.theme.clone(),
    ))
}

fn filter_existing_theme_names(catalog: &[ThemeCatalogEntry], names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| theme_by_name(catalog, name).is_some())
        .collect()
}

fn active_stack_from_requested(
    catalog: &[ThemeCatalogEntry],
    requested: Vec<String>,
    source: ActiveThemeSource,
    requested_name: Option<String>,
) -> ActiveThemeStack {
    let primary_exists = requested
        .first()
        .is_some_and(|name| name == "mode-aware" || theme_by_name(catalog, name).is_some());
    let filtered = filter_existing_theme_names(catalog, requested);
    if !primary_exists || filtered.is_empty() {
        ActiveThemeStack {
            stack: base_theme_stack("default"),
            source: ActiveThemeSource::DefaultFallback,
            requested_name,
        }
    } else {
        ActiveThemeStack {
            stack: filtered,
            source,
            requested_name,
        }
    }
}

/// The ANSI colors of the last of `themes` that writes any.
fn stack_palette<'a>(themes: impl DoubleEndedIterator<Item = &'a ThemeConfig>) -> Vec<String> {
    themes
        .rev()
        .find(|theme| !theme.palette.is_empty())
        .map(|theme| theme.palette.clone())
        .unwrap_or_default()
}

fn resolve_theme_stack(catalog: &[ThemeCatalogEntry], stack: &[String]) -> Option<ResolvedTheme> {
    if stack.is_empty() {
        return None;
    }
    let mut appearance = RuntimeAppearance::default();
    let mut plugins = BTreeMap::new();
    let mut theme_settings = ThemeSettingsConfig::default();
    for name in stack {
        let theme = theme_by_name(catalog, name)?;
        apply_theme_layer(&mut appearance, &mut plugins, &mut theme_settings, theme);
    }
    Some(ResolvedTheme {
        configured_provider_settings: BTreeMap::new(),
        appearance,
        palette: stack_palette(stack.iter().filter_map(|name| theme_by_name(catalog, name))),
        effects: None,
        plugins,
        settings: theme_settings,
    })
}

fn resolve_theme_stack_with_settings(
    catalog: &[ThemeCatalogEntry],
    stack: &[String],
    settings: &ThemePluginSettings,
) -> Option<ResolvedTheme> {
    let mut theme = if settings.appearance_themes.is_empty() && settings.component_themes.is_empty()
    {
        resolve_theme_stack(catalog, stack)?
    } else {
        resolve_split_theme_stack(catalog, stack, settings)?
    };
    apply_theme_settings_component_overrides(&mut theme, &settings.theme_settings);
    apply_settings_component_overrides(&mut theme, &settings.components);
    apply_settings_component_target_overrides(&mut theme, &settings.component_targets);
    Some(theme)
}

/// Resolve `selection` for a view: the theme, with the settings of its
/// component settings providers applied (stored for a preset, else
/// configured) and the configured settings of its external providers
/// recorded. External providers' stored settings are global and read when a
/// provider comes into use (`providers`), not per resolution.
fn resolve_live_selection(
    context: &(impl ServiceCaller + ?Sized),
    catalog: &[ThemeCatalogEntry],
    selection: &ThemeSelection,
    settings: &ThemePluginSettings,
) -> Result<ResolvedTheme, String> {
    let mut theme = resolve_picker_value(catalog, &selection.picker_value(), settings)
        .ok_or("theme not found")?;
    let mut overrides = BTreeMap::new();
    let mut configured_provider_settings = BTreeMap::new();
    for (id, provider) in &theme.settings.providers {
        let external = providers::is_external(&theme, id, provider);
        if !external && !theme.settings.component_settings.contains_key(id) {
            // Nothing in this theme applies such a provider's settings.
            continue;
        }
        let stored = if !external && matches!(selection, ThemeSelection::Preset { .. }) {
            let key = StorageKey::new(provider_storage_key(id, provider))
                .map_err(|error| error.to_string())?;
            context
                .storage_get(&StorageGetRequest::new(key))
                .map_err(|error| error.to_string())?
                .value
        } else {
            None
        };
        let value = if let Some(bytes) = stored {
            if bytes.len() > 65_536 {
                return Err("stored theme settings exceed 64 KiB".into());
            }
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|error| format!("invalid stored settings for {id}: {error}"))?
        } else if let Some(value) = settings.theme_settings.get(id) {
            serde_json::to_value(value).map_err(|error| error.to_string())?
        } else {
            continue;
        };
        if !value.is_object() {
            return Err(format!("settings for {id} must be an object"));
        }
        if external {
            let payload =
                ThemeSettingsPayload::from_value(&value).ok_or("invalid provider payload")?;
            configured_provider_settings.insert(id.clone(), payload);
        } else {
            overrides.insert(id.clone(), json_settings_to_toml(&value));
        }
    }
    theme.configured_provider_settings = configured_provider_settings;
    apply_theme_settings_component_overrides(&mut theme, &overrides);
    Ok(theme)
}

fn resolve_picker_value(
    catalog: &[ThemeCatalogEntry],
    value: &str,
    settings: &ThemePluginSettings,
) -> Option<ResolvedTheme> {
    match ThemeSelection::from_picker_value(value)? {
        ThemeSelection::Configured => {
            resolve_theme_stack_with_settings(catalog, &declared_theme_stack(settings), settings)
        }
        ThemeSelection::Preset { name } => resolve_theme_picker_selection(catalog, &name, settings),
    }
}

fn resolve_theme_picker_selection(
    catalog: &[ThemeCatalogEntry],
    name: &str,
    settings: &ThemePluginSettings,
) -> Option<ResolvedTheme> {
    let mut theme = resolve_theme_stack(catalog, &base_theme_stack(name))?;
    apply_theme_settings_component_overrides(&mut theme, &settings.theme_settings);
    apply_settings_component_overrides(&mut theme, &settings.components);
    apply_settings_component_target_overrides(&mut theme, &settings.component_targets);
    Some(theme)
}

fn resolve_split_theme_stack(
    catalog: &[ThemeCatalogEntry],
    active_stack: &[String],
    settings: &ThemePluginSettings,
) -> Option<ResolvedTheme> {
    let appearance_stack = if settings.appearance_themes.is_empty() {
        active_stack.to_vec()
    } else {
        normalize_theme_name_list(&settings.appearance_themes)
    };
    let component_stack = if settings.component_themes.is_empty() {
        active_stack.to_vec()
    } else {
        normalize_theme_name_list(&settings.component_themes)
    };
    if appearance_stack.is_empty() && component_stack.is_empty() {
        return None;
    }
    let mut appearance = RuntimeAppearance::default();
    let mut plugins = BTreeMap::new();
    let mut theme_settings = ThemeSettingsConfig::default();
    let appearance_stack = filter_existing_theme_names(catalog, appearance_stack);
    let palette = stack_palette(
        appearance_stack
            .iter()
            .filter_map(|name| theme_by_name(catalog, name)),
    );
    for name in appearance_stack {
        let theme = theme_by_name(catalog, &name)?;
        apply_theme_appearance_layer(&mut appearance, theme);
        apply_theme_plugin_layer(&mut plugins, &appearance_only_plugin_extensions(theme));
        apply_theme_settings_layer(&mut theme_settings, &theme.settings);
    }
    for name in filter_existing_theme_names(catalog, component_stack) {
        let theme = theme_by_name(catalog, &name)?;
        apply_theme_component_layer(&mut plugins, &mut theme_settings, theme);
    }
    Some(ResolvedTheme {
        configured_provider_settings: BTreeMap::new(),
        appearance,
        palette,
        effects: None,
        plugins,
        settings: theme_settings,
    })
}

fn normalize_theme_name_list(names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|name| normalized_theme_name(name))
        .collect()
}

fn apply_settings_component_overrides(
    theme: &mut ResolvedTheme,
    components: &BTreeMap<String, bmux_toml::Value>,
) {
    if components.is_empty() {
        return;
    }
    merge_decoration_component_overrides(theme, components);
}

fn apply_settings_component_target_overrides(
    theme: &mut ResolvedTheme,
    targets: &BTreeMap<String, bmux_toml::Value>,
) {
    if targets.is_empty() {
        return;
    }
    let Some(component_ids) = decoration_component_ids(theme) else {
        return;
    };
    let mut components = BTreeMap::new();
    for component_id in component_ids {
        for (pattern, target) in targets {
            if component_target_pattern_matches(pattern, &component_id) {
                components.insert(
                    component_id.clone(),
                    bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
                        "target".to_string(),
                        target.clone(),
                    )])),
                );
            }
        }
    }
    merge_decoration_component_overrides(theme, &components);
}

fn decoration_component_ids(theme: &ResolvedTheme) -> Option<Vec<String>> {
    let components = theme
        .plugins
        .get("bmux.decoration")?
        .as_table()?
        .get("components")?
        .as_table()?;
    Some(components.keys().cloned().collect())
}

fn component_target_pattern_matches(pattern: &str, component_id: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        return component_id
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('.'));
    }
    pattern == component_id
}

fn apply_theme_settings_component_overrides(
    theme: &mut ResolvedTheme,
    theme_settings: &BTreeMap<String, bmux_toml::Value>,
) {
    if theme_settings.is_empty() {
        return;
    }
    let mut components = BTreeMap::new();
    for (settings_id, value) in theme_settings {
        let Some(spec) = theme.settings.component_settings.get(settings_id) else {
            continue;
        };
        let Some(settings_table) = component_settings_table(value) else {
            continue;
        };
        for component_id in &spec.components {
            components.insert(
                component_id.clone(),
                bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
                    "settings".to_string(),
                    bmux_toml::Value::Table(settings_table.clone()),
                )])),
            );
        }
    }
    merge_decoration_component_overrides(theme, &components);
}

fn component_settings_table(value: &bmux_toml::Value) -> Option<bmux_toml::Table> {
    let table = value.as_table()?;
    Some(
        table
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    bmux_toml::Value::String(component_setting_string(value)),
                )
            })
            .collect(),
    )
}

fn component_setting_string(value: &bmux_toml::Value) -> String {
    match value {
        bmux_toml::Value::String(value) => value.clone(),
        bmux_toml::Value::Integer(value) => value.to_string(),
        bmux_toml::Value::Float(value) => value.to_string(),
        bmux_toml::Value::Boolean(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn merge_decoration_component_overrides(
    theme: &mut ResolvedTheme,
    components: &BTreeMap<String, bmux_toml::Value>,
) {
    if components.is_empty() {
        return;
    }
    let components_table = components
        .iter()
        .map(|(id, value)| (id.clone(), value.clone()))
        .collect::<bmux_toml::Table>();
    let overlay = bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
        "components".to_string(),
        bmux_toml::Value::Table(components_table),
    )]));
    let extension = theme
        .plugins
        .entry("bmux.decoration".to_string())
        .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
    merge_toml_value(extension, &overlay);
}

fn apply_theme_layer(
    appearance: &mut RuntimeAppearance,
    plugins: &mut BTreeMap<String, bmux_toml::Value>,
    settings: &mut ThemeSettingsConfig,
    theme: &ThemeConfig,
) {
    apply_theme_appearance_layer(appearance, theme);
    apply_theme_plugin_layer(plugins, &theme.plugins);
    apply_theme_settings_layer(settings, &theme.settings);
}

fn apply_theme_appearance_layer(appearance: &mut RuntimeAppearance, theme: &ThemeConfig) {
    appearance.apply_patch(&RuntimeAppearancePatch::from(theme));
    for (mode_id, mode_theme) in &theme.modes {
        let patch = appearance
            .modes
            .entry(normalized_theme_name(mode_id))
            .or_default();
        patch.merge(&RuntimeAppearancePatch::from(mode_theme));
    }
}

fn apply_theme_component_layer(
    plugins: &mut BTreeMap<String, bmux_toml::Value>,
    settings: &mut ThemeSettingsConfig,
    theme: &ThemeConfig,
) {
    let component_plugins = theme
        .plugins
        .iter()
        .map(|(plugin_id, extension)| {
            (
                plugin_id.clone(),
                component_only_plugin_extension(plugin_id, extension),
            )
        })
        .filter(|(_, extension)| !extension_is_empty(extension))
        .collect::<BTreeMap<_, _>>();
    apply_theme_plugin_layer(plugins, &component_plugins);
    apply_theme_settings_layer(settings, &theme.settings);
}

fn apply_theme_plugin_layer(
    plugins: &mut BTreeMap<String, bmux_toml::Value>,
    plugin_extensions: &BTreeMap<String, bmux_toml::Value>,
) {
    for (plugin_id, extension) in plugin_extensions {
        match plugins.get_mut(plugin_id) {
            Some(existing) => merge_toml_value(existing, extension),
            None => {
                plugins.insert(plugin_id.clone(), extension.clone());
            }
        }
    }
}

fn appearance_only_plugin_extensions(theme: &ThemeConfig) -> BTreeMap<String, bmux_toml::Value> {
    theme
        .plugins
        .iter()
        .map(|(plugin_id, extension)| {
            (
                plugin_id.clone(),
                appearance_only_plugin_extension(plugin_id, extension),
            )
        })
        .filter(|(_, extension)| !extension_is_empty(extension))
        .collect()
}

fn appearance_only_plugin_extension(
    plugin_id: &str,
    extension: &bmux_toml::Value,
) -> bmux_toml::Value {
    if plugin_id != "bmux.decoration" {
        return extension.clone();
    }
    let Some(table) = extension.as_table() else {
        return extension.clone();
    };
    let mut filtered = table.clone();
    for key in [
        "animation",
        "components",
        "input",
        "script",
        "script_access",
    ] {
        filtered.remove(key);
    }
    bmux_toml::Value::Table(filtered)
}

fn component_only_plugin_extension(
    plugin_id: &str,
    extension: &bmux_toml::Value,
) -> bmux_toml::Value {
    if plugin_id != "bmux.decoration" {
        return extension.clone();
    }
    let Some(table) = extension.as_table() else {
        return extension.clone();
    };
    let has_components = table
        .get("components")
        .and_then(bmux_toml::Value::as_table)
        .is_some_and(|components| !components.is_empty());
    let mut filtered = bmux_toml::Table::new();
    for key in [
        "components",
        "script",
        "script_access",
        "animation",
        "input",
    ] {
        if has_components && key == "script" {
            continue;
        }
        if let Some(value) = table.get(key) {
            filtered.insert(key.to_string(), value.clone());
        }
    }
    bmux_toml::Value::Table(filtered)
}

fn extension_is_empty(extension: &bmux_toml::Value) -> bool {
    extension.as_table().is_some_and(bmux_toml::Table::is_empty)
}

fn apply_theme_settings_layer(
    settings: &mut ThemeSettingsConfig,
    theme_settings: &ThemeSettingsConfig,
) {
    for (provider_id, provider) in &theme_settings.providers {
        settings
            .providers
            .insert(provider_id.clone(), provider.clone());
    }
    for (settings_id, component_settings) in &theme_settings.component_settings {
        settings
            .component_settings
            .insert(settings_id.clone(), component_settings.clone());
    }
    for (form_id, form) in &theme_settings.forms {
        settings.forms.insert(form_id.clone(), form.clone());
    }
}

fn merge_toml_value(base: &mut bmux_toml::Value, overlay: &bmux_toml::Value) {
    use bmux_config_composition::TomlCodec;
    let mut value = TomlCodec::from_toml(base.clone()).expect("theme values respect TOML bounds");
    value.overlay_replace(
        TomlCodec::from_toml(overlay.clone()).expect("theme overlay respects TOML bounds"),
    );
    *base = TomlCodec::to_toml(&value).expect("theme composition preserves TOML values");
}

fn read_persisted_theme_name(
    context: &(impl ThemeHostContext + ?Sized),
) -> Result<Option<String>, String> {
    let response = match context.storage_get(&StorageGetRequest::new(
        bmux_plugin_sdk::storage_key!("selected_theme"),
    )) {
        Ok(response) => response,
        Err(error) => {
            warn!(
                %error,
                data_dir = %context.connection_info().data_dir,
                key = STORAGE_SELECTED_APPEARANCE,
                "failed reading persisted theme selection",
            );
            return Err(error.to_string());
        }
    };
    let Some(value) = response.value else {
        info!(
            data_dir = %context.connection_info().data_dir,
            key = STORAGE_SELECTED_APPEARANCE,
            "no persisted theme selection found",
        );
        return Ok(None);
    };
    decode_theme_selection(&value)
}

fn load_theme_catalog(config_dir_candidates: &[std::path::PathBuf]) -> Vec<ThemeCatalogEntry> {
    let mut entries = vec![ThemeCatalogEntry {
        name: "default".to_string(),
        theme: ThemeConfig::default(),
    }];

    for (name, text) in bundled_theme_presets().iter().chain(presets::GALLERY) {
        if let Ok(theme) = bmux_toml::from_str::<ThemeConfig>(text) {
            upsert_theme_catalog_entry(&mut entries, (*name).to_string(), theme);
        }
    }

    // Candidate directories are highest priority first. Apply them in reverse
    // so the first candidate overrides fallback directories and bundled defaults.
    for dir in config_dir_candidates.iter().rev() {
        let themes_dir = dir.join("themes");
        let Ok(files) = switchy_fs::sync::read_dir_sorted(themes_dir) else {
            continue;
        };
        for entry in files {
            let path = entry.path();
            if path.extension().and_then(std::ffi::OsStr::to_str) == Some("toml") {
                load_theme_file(&path, &mut entries);
            }
        }
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

fn load_theme_file(path: &Path, entries: &mut Vec<ThemeCatalogEntry>) {
    let Some(name) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
        return;
    };
    let text = match switchy_fs::sync::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            warn!(path = %path.display(), %error, "failed reading theme file");
            entries.retain(|entry| entry.name != name);
            return;
        }
    };
    match bmux_toml::from_str::<ThemeConfig>(&text) {
        Ok(theme) => upsert_theme_catalog_entry(entries, name.to_string(), theme),
        Err(error) => {
            warn!(path = %path.display(), %error, "invalid theme file");
            // Do not silently substitute a lower-priority preset with the same name.
            entries.retain(|entry| entry.name != name);
        }
    }
}

const fn bundled_theme_presets() -> &'static [(&'static str, &'static str)] {
    &[
        ("hacker", include_str!("../assets/themes/hacker.toml")),
        ("cyberpunk", include_str!("../assets/themes/cyberpunk.toml")),
        ("retro", include_str!("../assets/themes/retro.toml")),
        ("minimal", include_str!("../assets/themes/minimal.toml")),
        (
            "pulse-border",
            include_str!("../assets/themes/pulse-border.toml"),
        ),
        (
            "rainbow-snake",
            include_str!("../assets/themes/rainbow-snake.toml"),
        ),
        (
            "performance",
            include_str!("../assets/themes/performance.toml"),
        ),
        ("pong", include_str!("../assets/themes/pong.toml")),
        ("tetris", include_str!("../assets/themes/tetris.toml")),
        (
            "mode-aware",
            include_str!("../assets/themes/mode-aware.toml"),
        ),
    ]
}

fn upsert_theme_catalog_entry(
    entries: &mut Vec<ThemeCatalogEntry>,
    name: String,
    mut theme: ThemeConfig,
) {
    theme.name.clone_from(&name);
    if let Some(existing) = entries.iter_mut().find(|entry| entry.name == name) {
        existing.theme = theme;
    } else {
        entries.push(ThemeCatalogEntry { name, theme });
    }
}

fn theme_catalog_plugin_ids(catalog: &[ThemeCatalogEntry]) -> Vec<String> {
    catalog
        .iter()
        .flat_map(|entry| entry.theme.plugins.keys().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn picker_options(
    catalog: &[ThemeCatalogEntry],
    settings: &ThemePluginSettings,
    active_name: &str,
) -> Vec<bmux_plugin_sdk::PromptOption> {
    let fallback = declared_theme_stack(settings);
    let appearance = if settings.appearance_themes.is_empty() {
        &fallback
    } else {
        &settings.appearance_themes
    };
    let components = if settings.component_themes.is_empty() {
        &fallback
    } else {
        &settings.component_themes
    };
    let label = format!(
        "Use configured theme{} — appearance: {}; components: {}",
        if active_name == CONFIGURED_SELECTION {
            " (active)"
        } else {
            ""
        },
        appearance.join(" → "),
        components.join(" → ")
    );
    let mut options = vec![bmux_plugin_sdk::PromptOption::new(
        CONFIGURED_SELECTION,
        label,
    )];
    options.extend(prompt_options(catalog, active_name));
    options
}

fn prompt_options(
    catalog: &[ThemeCatalogEntry],
    active_name: &str,
) -> Vec<bmux_plugin_sdk::PromptOption> {
    let preset = active_name.strip_prefix("preset:").unwrap_or(active_name);
    let active_name = theme_by_name(catalog, preset).map_or(preset, |theme| &theme.name);
    catalog
        .iter()
        .map(|entry| {
            let mut label = entry.name.clone();
            if entry.name == active_name {
                label.push_str(" (active)");
            }
            bmux_plugin_sdk::PromptOption::new(
                ThemeSelection::Preset {
                    name: entry.name.clone(),
                }
                .picker_value(),
                label,
            )
        })
        .collect()
}

fn selected_index(catalog: &[ThemeCatalogEntry], active_name: &str) -> usize {
    if active_name == CONFIGURED_SELECTION {
        return 0;
    }
    let active_name = active_name.strip_prefix("preset:").unwrap_or(active_name);
    let active_name = theme_by_name(catalog, active_name).map_or(active_name, |theme| &theme.name);
    catalog
        .iter()
        .position(|entry| entry.name == active_name)
        .map_or(0, |index| index + 1)
}

fn theme_by_name<'a>(catalog: &'a [ThemeCatalogEntry], name: &str) -> Option<&'a ThemeConfig> {
    // Preserve explicitly named user themes; the deprecated bundled name is
    // only a lookup fallback, never a second catalog/picker entry.
    catalog
        .iter()
        .find(|entry| entry.name == name)
        .or_else(|| {
            (name == "pulse-demo")
                .then(|| catalog.iter().find(|entry| entry.name == "pulse-border"))
                .flatten()
        })
        .or_else(|| {
            // A package's, where its name alone says which one is meant.
            let named = |entry: &&ThemeCatalogEntry| {
                entry
                    .name
                    .rsplit_once('/')
                    .is_some_and(|(_, own)| own == name)
            };
            catalog.iter().find(named)
        })
        .map(|entry| &entry.theme)
}

async fn try_apply_theme_extensions(
    host: &ThemeHost,
    theme: &ResolvedTheme,
    plugin_ids: &[String],
    config_dir_candidates: &[String],
) -> Result<(), String> {
    // Only the decoration plugin keeps theme extensions per view; refuse the
    // others before applying any. Shaders go to the view's client instead ([`shaders`]).
    let mut others = plugin_ids.iter().filter(|id| *id != shaders::EXTENSION);
    if let Some(plugin_id) = others.find(|id| *id != "bmux.decoration") {
        return Err(format!(
            "{plugin_id}: caller-scoped theme extensions are unsupported"
        ));
    }
    for plugin_id in plugin_ids.iter().filter(|id| *id != shaders::EXTENSION) {
        let toml = match theme.plugins.get(plugin_id) {
            Some(extension) => {
                bmux_toml::to_string(extension).map_err(|error| format!("{plugin_id}: {error}"))?
            }
            None => String::new(),
        };
        let request = ApplyThemeExtensionArgs {
            toml,
            config_dir_candidates: config_dir_candidates.to_vec(),
        };
        let has_extension = !request.toml.trim().is_empty();
        let payload = bmux_plugin_sdk::encode_service_message(&request)
            .map_err(|error| format!("{plugin_id}: {error}"))?;
        let capability = format!("{plugin_id}.write");
        info!(
            plugin_id = %plugin_id,
            capability = %capability,
            has_extension,
            "applying theme extension",
        );
        if let Err(error) = execute_theme_extension_apply(host, &capability, payload).await {
            warn!(
                %error,
                plugin_id = %plugin_id,
                capability = %capability,
                interface = "theme-extension",
                operation = "apply",
                "theme extension apply failed",
            );
            return Err(format!("{plugin_id}: {error}"));
        }
        info!(
            plugin_id = %plugin_id,
            capability = %capability,
            has_extension,
            "theme extension apply completed",
        );
    }
    Ok(())
}

async fn execute_theme_extension_apply(
    host: &ThemeHost,
    capability: &str,
    payload: Vec<u8>,
) -> std::result::Result<(), String> {
    if capability == "bmux.decoration.write" {
        let request: ApplyThemeExtensionArgs =
            bmux_plugin_sdk::decode_service_message(&payload).map_err(|error| error.to_string())?;
        let applied = match (host.look.unattended, host.caller_client_id) {
            (true, Some(client)) => {
                bmux_decoration_plugin_api::decoration_coordination_v1::v1::Client::remote(
                    host.services.clone(),
                )
                .apply_view_theme_extension_for(client, request.toml, request.config_dir_candidates)
                .await
            }
            _ => {
                host.decoration()
                    .apply_view_theme_extension(request.toml, request.config_dir_candidates)
                    .await
            }
        };
        return applied
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("decoration rejected theme: {error:?}"));
    }
    let capability = capability.to_string();
    host.blocking("theme-extension-apply", move |host| {
        host.call_service_raw(
            &capability,
            ServiceKind::Command,
            "theme-extension",
            "apply",
            payload,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    })
    .await?
}

fn normalized_theme_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::ThemeView as ThemePlugin;
    pub fn checked_test_router(
        router: bmux_plugin::test_support::TestServiceRouter,
    ) -> bmux_plugin::test_support::TestServiceRouter {
        std::sync::Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |caller, client, capability, kind, interface, operation, payload| {
                if !bmux_plugin_sdk::service_contract::is_checked(&payload) {
                    return router(
                        caller, client, capability, kind, interface, operation, payload,
                    );
                }
                let checked_interface =
                    bmux_plugin_sdk::service_contract::interface_id_for(interface, &payload)?;
                let contract = <bmux_decoration_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(checked_interface)
                .or_else(|| <control_contract::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(checked_interface))
                .or_else(|| <bmux_theme_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(checked_interface))
                .or_else(|| <bmux_shaders_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(checked_interface))
                .or_else(|| <bmux_snapshot_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(checked_interface))
                    .expect("mock service must have a declared generated contract");
                let request =
                    bmux_plugin_sdk::service_contract::decode_for(interface, contract, &payload)?
                        .to_vec();
                let response = router(
                    caller,
                    client,
                    capability,
                    kind,
                    checked_interface,
                    operation,
                    request,
                )?;
                Ok(bmux_plugin_sdk::service_contract::encode_response(
                    &response,
                ))
            },
        )
    }

    /// `router`, with no changes to borders stored: resolving a theme reads them.
    fn plain_borders(router: TestServiceRouter) -> TestServiceRouter {
        Arc::new(
            #[allow(clippy::result_large_err)] // The test router's signature.
            move |caller, client, capability, kind, interface, operation, payload| {
                if capability == "bmux.storage" && operation == "get" {
                    let request: StorageGetRequest = decode_service_message(&payload)?;
                    if ["border_changes", "chosen_effects"].contains(&request.key.as_str()) {
                        return encode_service_message(&StorageGetResponse { value: None });
                    }
                }
                router(
                    caller, client, capability, kind, interface, operation, payload,
                )
            },
        )
    }

    use super::*;
    use bmux_plugin::test_support::{TestServiceRouter, install_test_service_router};
    use bmux_plugin_sdk::StorageSetRequest;
    use bmux_plugin_sdk::{
        ApiVersion, HostMetadata, HostScope, NativeServiceContext, ProviderId, RegisteredService,
        ServiceKind, ServiceRequest, ServiceResponse, StorageGetResponse, decode_service_message,
        encode_service_message,
    };
    use std::sync::{Arc, Mutex};

    /// Test-only host authority: always live, never cancelled. Stands in for
    /// the admitted invocation scope a real host binds per call.
    struct TestAuthority;
    impl bmux_plugin_sdk::PluginCallbackAuthoritySource for TestAuthority {
        fn check_live(&self) -> bmux_plugin_sdk::definition::PluginResult<()> {
            Ok(())
        }
        fn enter_adapter_entry(
            &self,
            _: bmux_plugin_sdk::definition::LoadedInstanceId,
        ) -> bmux_plugin_sdk::definition::PluginResult<bmux_plugin_sdk::PluginCallbackEntryGuard>
        {
            Ok(bmux_plugin_sdk::PluginCallbackEntryGuard::from_host(()))
        }
        fn cancelled(&self) -> bmux_plugin_sdk::PluginCallbackSettlement {
            Box::pin(std::future::pending())
        }
    }

    /// Test-only selected executor that runs already entered callbacks on a
    /// blocking worker after revalidating the entry.
    struct TestExecutor;
    impl bmux_plugin_sdk::PluginCallbackExecution for TestExecutor {
        fn execute(
            &self,
            _: bmux_plugin_sdk::PluginCallbackAuthority,
            _: bmux_plugin_sdk::definition::LoadedInstanceId,
            _: bmux_plugin_sdk::PluginBlockingCallback,
        ) -> bmux_plugin_sdk::PluginCallbackSettlement {
            Box::pin(async {
                Err(PluginCommandError::unavailable(
                    "test executor requires a prepared entry",
                ))
            })
        }
        fn execute_entered(
            &self,
            authority: bmux_plugin_sdk::PluginCallbackAuthority,
            instance: bmux_plugin_sdk::definition::LoadedInstanceId,
            entry: bmux_plugin_sdk::PluginCallbackEntryGuard,
            callback: bmux_plugin_sdk::PluginBlockingCallback,
        ) -> bmux_plugin_sdk::PluginCallbackSettlement {
            Box::pin(async move {
                entry.validate_for(&authority, instance)?;
                switchy_async::task::spawn_blocking(move || {
                    entry.validate_for(&authority, instance)?;
                    let result = callback();
                    drop(entry);
                    result
                })
                .await
                .map_err(|error| PluginCommandError::failed(error.to_string()))?
            })
        }
    }

    fn checked_invocation(
        context: &NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginCallContext {
        bmux_plugin_sdk::definition::PluginCallContext {
            callback_execution: Some(bmux_plugin_sdk::PluginCallbackContext::from_host(
                bmux_plugin_sdk::PluginCallbackAuthority::from_host(Arc::new(TestAuthority)),
                bmux_plugin_sdk::PluginCallbackExecutor::from_host(Arc::new(TestExecutor)),
            )),
            invocation_id: context.cancellation.invocation_id.clone(),
            cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
            host_services: None,
        }
    }

    #[switchy_async::test(flavor = "multi_thread")]
    async fn checked_theme_mismatch_prevents_actual_provider_invocation() {
        use bmux_plugin_sdk::PluginContract;
        // Every provider body that runs reads the explicit default first.
        let calls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let router: TestServiceRouter = Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |_, _, capability, _, _, operation, _| {
                assert_eq!((capability, operation), ("bmux.storage", "get"));
                observed.fetch_add(1, switchy_thread::sync::atomic::Ordering::SeqCst);
                encode_service_message(&StorageGetResponse { value: None })
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let plugin = crate::ThemePlugin::default();
        let base = service_context(None);
        plugin.bind_roots_for_test(None, base.connection.clone());
        assert_eq!(
            <crate::control_contract::Contract as PluginContract>::service_contract_for(
                "theme-state"
            ),
            Some(SERVICE_CONTRACT),
        );
        assert_ne!(SERVICE_CONTRACT, [] as [u8; 0]);
        assert!(bmux_plugin_sdk::service_contract::encode("theme-state", &[], b"request").is_err());
        assert!(bmux_plugin_sdk::service_contract::decode_response(b"legacy response").is_err());
        for (contract, accepted) in [(&[0_u8; 32][..], false), (SERVICE_CONTRACT, true)] {
            let mut context = service_context(None);
            context.request.payload = bmux_plugin_sdk::service_contract::encode(
                "theme-state",
                contract,
                &context.request.payload,
            )
            .unwrap();
            let call =
                bmux_plugin_sdk::author::Call::from_service(checked_invocation(&context), &context)
                    .with_bound_host(Some(routed_services(
                        bmux_plugin::test_support::test_service_router(),
                    )));
            let result = control_contract::theme_state::v1::dispatch(&plugin, call, context).await;
            assert_eq!(result.is_ok(), accepted, "{result:?}");
            assert_eq!(
                calls.load(switchy_thread::sync::atomic::Ordering::SeqCst) > 0,
                accepted,
                "only an accepted frame reaches the provider"
            );
            if let Ok(response) = result {
                assert!(response.error.is_none(), "{:?}", response.error);
                let payload =
                    bmux_plugin_sdk::service_contract::decode_response(&response.payload).unwrap();
                let _: RuntimeAppearance = decode_service_message(payload).unwrap();
            }
        }
    }

    #[test]
    fn generated_appearance_preserves_neutral_wire_shape() {
        let mut appearance = RuntimeAppearance::default();
        appearance.content_effects.insert(
            "base".into(),
            bmux_appearance::RuntimeContentEffect {
                background_blend: Some(bmux_appearance::RuntimeContentBlend {
                    color: "#123456".into(),
                    amount_permille: 750,
                }),
                ..Default::default()
            },
        );
        let patch = RuntimeAppearancePatch {
            foreground: Some("#abcdef".into()),
            content_effects: BTreeMap::from([(
                "base".into(),
                RuntimeContentEffectPatch {
                    enabled: Some(false),
                    scope: Some(RuntimeContentEffectScope::Cells),
                    when_bg: Some(RuntimeContentEffectBgPredicate::Default),
                    background_blend: RuntimeContentBlendPatch {
                        color: Some("#112233".into()),
                        amount_permille: Some(125),
                    },
                },
            )]),
            ..Default::default()
        };
        appearance.modes.insert("copy".into(), patch);
        let generated = control_contract::theme_state::Appearance::from(appearance.clone());
        assert_eq!(
            encode_service_message(&generated).unwrap(),
            encode_service_message(&appearance).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&generated).unwrap(),
            serde_json::to_value(&appearance).unwrap()
        );
        let decoded: RuntimeAppearance =
            decode_service_message(&encode_service_message(&generated).unwrap()).unwrap();
        assert_eq!(decoded, appearance);
    }

    #[test]
    fn generated_scope_requests_preserve_legacy_wire_shape() {
        #[derive(Serialize)]
        struct LegacyScope {
            scope: String,
            attributes: BTreeMap<String, String>,
        }
        let legacy = LegacyScope {
            scope: "directory".into(),
            attributes: BTreeMap::from([("cwd".into(), "/project".into())]),
        };
        let generated = control_contract::theme_state::client::ActiveAppearanceForScopeRequest {
            scope: legacy.scope.clone(),
            attributes: legacy.attributes.clone(),
        };
        assert_eq!(
            encode_service_message(&generated).unwrap(),
            encode_service_message(&legacy).unwrap()
        );
    }

    /// Whether a test overrides the configuration, which it does for the whole process: tests
    /// beside it wait, so as not to load what it means for itself.
    pub struct ProcessOverrides;

    static OVERRIDDEN: std::sync::RwLock<()> = std::sync::RwLock::new(());
    thread_local! {
        static OVERRIDES_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    impl ProcessOverrides {
        /// Held while the overrides are read; nothing for the test that made them.
        pub fn read() -> Option<std::sync::RwLockReadGuard<'static, ()>> {
            let held = || {
                OVERRIDDEN
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
            (!OVERRIDES_HERE.get()).then(held)
        }

        /// Load with `overrides` on this thread while `test` runs.
        fn with(overrides: ConfigLoadOverrides, test: impl FnOnce()) {
            let _alone = OVERRIDDEN
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _overrides = bmux_config::push_process_config_overrides(overrides);
            OVERRIDES_HERE.set(true);
            test();
            OVERRIDES_HERE.set(false);
        }
    }

    pub fn temp_theme_dir(label: &str) -> std::path::PathBuf {
        let dir = bmux_test_support::scratch_dir(&format!("bmux-theme-{label}"));
        // In a simulator build the plugin's files are simulated: there too.
        switchy_fs::sync::create_dir_all(&dir).expect("theme directory");
        dir
    }

    #[test]
    fn picker_identity_does_not_collide_with_theme_names() {
        for name in ["configured:", "preset:hacker", "hacker"] {
            let selection = ThemeSelection::Preset {
                name: name.to_string(),
            };
            assert_eq!(
                ThemeSelection::from_picker_value(&selection.picker_value()),
                Some(selection)
            );
        }
        assert_eq!(
            ThemeSelection::from_picker_value(CONFIGURED_SELECTION),
            Some(ThemeSelection::Configured)
        );
        assert!(ThemeSelection::from_picker_value("unqualified").is_none());
        assert!(ThemeSelection::from_picker_value("preset:").is_none());
        assert!(ThemeSelection::from_picker_value("preset:  ").is_none());
    }

    #[test]
    fn selection_records_decode_legacy_configured_and_reject_unknown_versions() {
        assert_eq!(
            decode_theme_selection(b"hacker").expect("legacy"),
            Some("hacker".into())
        );
        assert_eq!(
            decode_theme_selection(br#"{"version":1,"preset":null}"#).expect("configured"),
            None
        );
        assert!(decode_theme_selection(br#"{"version":2,"preset":null}"#).is_err());
        assert!(decode_theme_selection(br#"{"version":1}"#).is_err());
        assert!(decode_theme_selection(br#"{"version":1,"preset":" "}"#).is_err());
        assert!(decode_theme_selection(br#"{"version":1,"preset":null,"extra":true}"#).is_err());
        assert!(decode_theme_selection(br#"{"version":1,"version":1,"preset":null}"#).is_err());
        assert!(decode_theme_selection(b"{broken").is_err());
        assert!(decode_theme_selection(b"").is_err());
    }

    #[test]
    fn configured_picker_resolves_full_split_composition() {
        let settings: ThemePluginSettings = bmux_toml::from_str(
            r#"
            appearance_themes = ["performance", "mode-aware"]
            component_themes = ["performance", "pulse-border"]
        "#,
        )
        .expect("settings");
        let catalog = load_theme_catalog(&[]);
        let configured =
            resolve_picker_value(&catalog, CONFIGURED_SELECTION, &settings).expect("configured");
        let expected = resolve_theme_stack_with_settings(
            &catalog,
            &declared_theme_stack(&settings),
            &settings,
        )
        .expect("expected");
        assert_eq!(configured.plugins, expected.plugins);
        assert_eq!(configured.appearance, expected.appearance);
        let options = picker_options(&catalog, &settings, CONFIGURED_SELECTION);
        assert_eq!(options.len(), catalog.len() + 1);
        assert_eq!(selected_index(&catalog, CONFIGURED_SELECTION), 0);
    }

    /// The host a provider body gets for a call made from `context` now: its
    /// caller, settings and connection, and services routed to the router
    /// installed on this thread.
    pub fn host(context: &NativeServiceContext) -> ThemeHost {
        ThemeHost {
            services: routed_services(bmux_plugin::test_support::test_service_router()),
            caller_client_id: context.caller_client_id,
            settings: context.settings.clone(),
            connection: context.connection.clone(),
            look: crate::looks::Overrides::default(),
        }
    }

    impl ThemeHostContext for NativeServiceContext {
        fn settings_value(&self) -> Option<&bmux_toml::Value> {
            self.settings.as_ref()
        }

        fn connection_info(&self) -> &HostConnectionInfo {
            &self.connection
        }
    }

    /// The host a body gets for a call routed through `context`'s own
    /// host services.
    pub fn command_host(context: &NativeCommandContext) -> ThemeHost {
        ThemeHost {
            services: context.host_service_port.clone().unwrap_or_else(|| {
                routed_services(bmux_plugin::test_support::test_service_router())
            }),
            caller_client_id: context.caller_client_id,
            settings: context.settings.clone(),
            connection: context.connection.clone(),
            look: crate::looks::Overrides::default(),
        }
    }

    /// `.now()` runs an async body to completion from a synchronous test.
    pub trait Now: std::future::Future + Sized {
        fn now(self) -> Self::Output {
            block(self)
        }
    }
    impl<F: std::future::Future> Now for F {}

    /// Run an async body to completion from a synchronous test.
    pub fn block<F: std::future::Future>(future: F) -> F::Output {
        switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    fn respond<T: Serialize>(result: Result<T, String>) -> ServiceResponse {
        result.map_or_else(
            |error| ServiceResponse::error("provider_failed", error),
            |value| ServiceResponse::ok(encode_service_message(&value).expect("response")),
        )
    }

    impl ThemeView {
        /// Serve one theme operation on this view state from `context`, the
        /// way the plugin's providers do once a view is entered.
        fn invoke_service(&self, context: &NativeServiceContext) -> ServiceResponse {
            block(self.serve(context))
        }

        // One flat routing table over every operation the view serves.
        #[allow(clippy::too_many_lines)]
        async fn serve(&self, context: &NativeServiceContext) -> ServiceResponse {
            use control_contract::theme_control_v1::client as control;
            use control_contract::theme_state::client as state;
            if let Err(error) = self.check_recovery() {
                return ServiceResponse::error("theme_recovery_required", error);
            }
            let host = host(context);
            let payload = &context.request.payload;
            macro_rules! request {
                ($ty:ty) => {
                    match decode_service_message::<$ty>(payload) {
                        Ok(request) => request,
                        Err(error) => {
                            return ServiceResponse::error("invalid_request", error.to_string());
                        }
                    }
                };
            }
            let operation = context.request.operation.as_str();
            match (context.request.service.interface_id.as_str(), operation) {
                ("theme-control-v1", "set-component-settings") => {
                    let req = request!(control::SetComponentSettingsRequest);
                    respond(Ok(self
                        .set_component_settings(
                            &host,
                            req.expected_revision,
                            &req.provider,
                            &req.json,
                        )
                        .await))
                }
                ("theme-control-v1", "apply-external-form") => {
                    let req = request!(control::ApplyExternalFormRequest);
                    respond(Ok(self
                        .apply_external_form(&host, req.expected_revision, &req.provider, &req.json)
                        .await))
                }
                ("theme-control-v1", "current") => respond(self.current(&host).await),
                ("theme-control-v1", "begin-preview") => {
                    let req = request!(control::BeginPreviewRequest);
                    respond(Ok(self.begin_preview(&host, req.expected_revision).await))
                }
                ("theme-control-v1", "renew-preview") => {
                    let req = request!(control::RenewPreviewRequest);
                    respond(Ok(self.renew_preview(&host, req.token).await))
                }
                ("theme-control-v1", "preview") => {
                    let req = request!(control::PreviewRequest);
                    respond(Ok(self
                        .preview_theme(&host, req.token, &req.selection)
                        .await))
                }
                ("theme-control-v1", "confirm-preview") => {
                    let req = request!(control::ConfirmPreviewRequest);
                    respond(Ok(self
                        .confirm_preview(&host, req.token, req.selection)
                        .await))
                }
                ("theme-control-v1", "cancel-preview") => {
                    let req = request!(control::CancelPreviewRequest);
                    respond(Ok(self.cancel_preview(&host, req.token).await))
                }
                ("theme-control-v1", "refresh") => {
                    let req = request!(control::RefreshRequest);
                    respond(Ok(self
                        .refresh_live_theme(&host, req.expected_revision)
                        .await))
                }
                ("theme-control-v1", "select") => {
                    let req = request!(control::SelectRequest);
                    respond(Ok(self
                        .select_live_theme(&host, req.expected_revision, req.selection)
                        .await))
                }
                ("theme-state", "active-appearance") => respond(
                    active_runtime_appearance(&host)
                        .map(control_contract::theme_state::Appearance::from)
                        .ok_or_else(|| "active theme was not found".to_string()),
                ),
                ("theme-state", "active-appearance-for-cwd") => {
                    let req = request!(state::ActiveAppearanceForCwdRequest);
                    respond(
                        active_runtime_appearance_for_cwd(&host, &req.cwd)
                            .map(control_contract::theme_state::Appearance::from)
                            .ok_or_else(|| "active theme was not found for cwd".to_string()),
                    )
                }
                ("theme-state", "active-appearance-for-scope") => {
                    let req = request!(state::ActiveAppearanceForScopeRequest);
                    let target = ConfigScopeTarget {
                        name: req.scope,
                        attributes: req.attributes,
                    };
                    respond(
                        active_runtime_appearance_for_scope(&host, target)
                            .map(control_contract::theme_state::Appearance::from)
                            .ok_or_else(|| "active theme was not found for scope".to_string()),
                    )
                }
                (interface, operation) => ServiceResponse::error(
                    "unsupported_operation",
                    format!("{interface}/{operation}"),
                ),
            }
        }
    }

    fn selected_test_services() -> bmux_plugin_sdk::PluginHostServices {
        routed_services(bmux_plugin::test_support::test_service_router())
    }

    /// Host services routed to `captured`, else to the router installed on
    /// the calling thread. Provider bodies run synchronous host work on the
    /// blocking pool, where no thread-local router is installed, so the host
    /// a test hands a provider captures the router it installed.
    pub fn routed_services(
        captured: Option<TestServiceRouter>,
    ) -> bmux_plugin_sdk::PluginHostServices {
        routed_services_while(captured, None)
    }

    /// [`routed_services`] that refuse every call once `open` is cleared, as
    /// an invocation's host services do once the invocation has returned.
    pub fn routed_services_while(
        captured: Option<TestServiceRouter>,
        open: Option<Arc<switchy_thread::sync::atomic::AtomicBool>>,
    ) -> bmux_plugin_sdk::PluginHostServices {
        // The test router ABI returns PluginError by value.
        #[allow(clippy::result_large_err)]
        let route = Arc::new(
            move |capability: &str,
                  kind: ServiceKind,
                  interface: &str,
                  operation: &str,
                  payload: Vec<u8>| {
                if open
                    .as_ref()
                    .is_some_and(|open| !open.load(switchy_thread::sync::atomic::Ordering::Acquire))
                {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "invocation closed".into(),
                    });
                }
                let router = captured
                    .clone()
                    .or_else(bmux_plugin::test_support::test_service_router)
                    .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "test service router not installed".into(),
                    })?;
                router(
                    "bmux.theme",
                    None,
                    capability,
                    kind,
                    interface,
                    operation,
                    payload,
                )
            },
        );
        let synchronous = Arc::clone(&route);
        bmux_plugin_sdk::PluginHostServices::new(move |request| {
            synchronous(
                request.capability,
                request.kind,
                request.interface,
                request.operation,
                request.payload.to_vec(),
            )
        })
        // Generated clients call through the asynchronous route.
        .with_async(move |request| {
            let route = Arc::clone(&route);
            Box::pin(async move {
                route(
                    &request.capability,
                    request.kind,
                    &request.interface,
                    &request.operation,
                    request.payload,
                )
            })
        })
    }

    #[switchy_async::test]
    async fn picker_checked_fixture_validates_before_mock_effects() {
        use bmux_plugin_sdk::{HostServiceRequest, PluginContract};
        use switchy_thread::sync::atomic::{AtomicUsize, Ordering};
        let effects = Arc::new(AtomicUsize::new(0));
        let observed = effects.clone();
        let router: TestServiceRouter = Arc::new(
            // Match the test host's required by-value error callback ABI.
            #[allow(clippy::result_large_err)]
            move |_, _, _, _, interface, operation, payload| {
                assert_eq!(interface, "theme-control-v1");
                assert_eq!(operation, "current");
                decode_service_message::<()>(&payload).expect("unwrapped generated request");
                observed.fetch_add(1, Ordering::SeqCst);
                encode_service_message(&control_contract::theme_control_v1::Snapshot {
                    revision: 0,
                    selection: ThemeSelection::Configured,
                })
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let context = picker_context();
        let wrong = bmux_plugin_sdk::service_contract::encode(
            "theme-control-v1",
            &[0; 32],
            &encode_service_message(&()).unwrap(),
        )
        .unwrap();
        assert!(
            context
                .host_service_port
                .as_ref()
                .unwrap()
                .invoke(HostServiceRequest::new(
                    "bmux.theme.write",
                    ServiceKind::Command,
                    "theme-control-v1",
                    "current",
                    &wrong
                ))
                .is_err()
        );
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        let mut control = PickerControl {
            transport: PickerTransport::Context(Box::new(context.clone())),
        };
        assert_eq!(
            control_contract::theme_control_v1::client::current(&mut control)
                .await
                .unwrap()
                .revision,
            0
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert!(
            <control_contract::Contract as PluginContract>::service_contract_for(
                "theme-control-v1"
            )
            .is_some()
        );
    }

    #[switchy_async::test]
    async fn selected_theme_checkpoint_fixture_preserves_coordinator_authority() {
        use bmux_decoration_plugin::declaration::provides::decoration_commands::v1::DecorationCommands as _;
        // Drive the decoration provider with the caller identity the host
        // attributes to a call: this fixture covers coordinator (caller
        // plugin) authority over a personal view's checkpoints.
        let decoration = bmux_decoration_plugin::DecorationPlugin::new();
        let coordinator = decoration_call("bmux.theme", switchy_uuid::Uuid::from_u128(0x72));
        assert!(
            decoration
                .checkpoint_view_script_state(&coordinator)
                .await
                .expect("coordinator checkpoint")
                .is_ok()
        );
        let foreign = decoration_call("other.plugin", switchy_uuid::Uuid::from_u128(0x72));
        let refused = decoration
            .checkpoint_view_script_state(&foreign)
            .await
            .expect_err("a foreign plugin may not checkpoint");
        assert!(
            refused.message.contains("only the theme coordinator"),
            "{refused:?}"
        );
    }

    /// A call to the decoration provider as the host admits it: from
    /// `caller_plugin`, on behalf of `client`.
    fn decoration_call(
        caller_plugin: &str,
        client: switchy_uuid::Uuid,
    ) -> bmux_plugin_sdk::author::Call {
        let mut context = service_context(None);
        context.plugin_id = "bmux.decoration".into();
        context.caller_client_id = Some(client);
        context.request.caller_plugin_id = caller_plugin.into();
        bmux_plugin_sdk::author::Call::from_service(
            bmux_plugin_sdk::definition::PluginCallContext {
                callback_execution: None,
                invocation_id: context.cancellation.invocation_id.clone(),
                cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
                host_services: None,
            },
            &context,
        )
    }

    /// One frontend activation's prompt and action ports, the prompt inbox
    /// the test answers from, and what keeps the activation and its action
    /// inbox alive.
    fn picker_ports() -> (
        bmux_plugin::activation_ports::Ports,
        bmux_plugin::prompt::PromptInbox,
        (
            bmux_plugin_runtime::ActivationScope,
            bmux_plugin::action_dispatch::ActionDispatchInbox,
        ),
    ) {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        owner.mark_active().expect("active");
        let (prompt, prompts) = PromptPort::channel(owner.clone(), 4).expect("prompt port");
        let (actions, action_inbox) =
            ActionDispatchPort::channel(owner.clone(), 4).expect("action port");
        ((prompt, actions), prompts, (owner, action_inbox))
    }

    fn picker_context() -> NativeCommandContext {
        let lifecycle = lifecycle_context(None);
        NativeCommandContext {
            plugin_id: lifecycle.plugin_id,
            command: "pick-theme".to_string(),
            arguments: Vec::new(),
            required_capabilities: lifecycle.required_capabilities,
            provided_capabilities: lifecycle.provided_capabilities,
            services: lifecycle.services,
            available_capabilities: lifecycle.available_capabilities,
            enabled_plugins: lifecycle.enabled_plugins,
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            active_keybindings: Vec::new(),
            host: lifecycle.host,
            connection: lifecycle.connection,
            settings: None,
            plugin_settings_map: BTreeMap::new(),
            caller_client_id: None,
            invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
            host_service_port: Some(selected_test_services()),
            host_kernel_bridge: None,
        }
    }

    #[switchy_async::test]
    #[serial_test::serial(theme_prompt_host)]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn picker_rejection_and_closed_events_do_not_apply_themes() {
        let calls = Arc::new(Mutex::new(0_usize));
        let observed = calls.clone();
        let router: TestServiceRouter = Arc::new(move |_, _, capability, _, _, _, _| {
            if capability == "bmux.theme.write" {
                return encode_service_message(&control_contract::theme_control_v1::Snapshot {
                    revision: 0,
                    selection: ThemeSelection::Configured,
                });
            }
            // The picker reads persisted provider settings before it opens;
            // reads are not theme application.
            if capability == "bmux.storage" {
                return encode_service_message(&StorageGetResponse { value: None });
            }
            *observed.lock().expect("calls") += 1;
            Ok(Vec::new())
        });
        let _router = install_test_service_router(checked_test_router(router));
        let (ports, mut prompts, _frontend) = picker_ports();
        let host = async {
            let request = prompts.recv().await.expect("prompt");
            switchy_async::task::yield_now().await;
            request
                .respond(PromptResponse::RejectedBusy)
                .expect("response");
        };
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::join!(run_theme_picker(picker_context(), ports), host);
        })
        .await
        .expect("picker must finish without spinning");
        assert_eq!(*calls.lock().expect("calls"), 0);
    }

    #[switchy_async::test]
    #[serial_test::serial(theme_prompt_host)]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn picker_previews_selection_queued_before_cancellation() {
        let operations = Arc::new(Mutex::new(Vec::<String>::new()));
        let observed = operations.clone();
        let router: TestServiceRouter = Arc::new(
            move |_, _, capability, _, _, operation, _| match (capability, operation) {
                ("bmux.theme.write", "current") => {
                    encode_service_message(&control_contract::theme_control_v1::Snapshot {
                        revision: 0,
                        selection: ThemeSelection::Configured,
                    })
                }
                ("bmux.theme.write", "begin-preview") => {
                    observed.lock().expect("operations").push(operation.into());
                    encode_service_message(&Ok::<u64, String>(7))
                }
                ("bmux.theme.write", "preview" | "cancel-preview") => {
                    observed.lock().expect("operations").push(operation.into());
                    encode_service_message(&Ok::<(), String>(()))
                }
                ("bmux.storage", "get") => {
                    encode_service_message(&StorageGetResponse { value: None })
                }
                _ => encode_service_message(&()),
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let (ports, mut prompts, _frontend) = picker_ports();
        let host = async {
            let request = prompts.recv().await.expect("prompt");
            // The attach host handles a navigation key and then Esc in one
            // pass: the selection event is queued before the cancellation,
            // with no chance for the picker to run in between.
            request
                .emit(PromptEvent::SelectionChanged {
                    index: 1,
                    value: "preset:cyberpunk".into(),
                })
                .expect("event");
            request
                .respond(PromptResponse::Cancelled)
                .expect("response");
        };
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::join!(run_theme_picker(picker_context(), ports), host);
        })
        .await
        .expect("picker must settle");
        assert_eq!(
            &*operations.lock().expect("operations"),
            &["begin-preview", "preview", "cancel-preview"],
            "a selection the host emitted before cancelling must be previewed and then restored"
        );
    }

    /// The kept instance is torn down while its picker holds a preview and
    /// its attachment stays connected: the picker's task is aborted inside
    /// the closing instance scope, where it can no longer spawn its cleanup,
    /// and the instance's deactivation restores the preview through the
    /// route the picker captured, exactly once.
    #[switchy_async::test]
    #[serial_test::serial(theme_prompt_host)]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn tearing_down_the_kept_instance_mid_preview_restores_it() {
        let operations = Arc::new(Mutex::new(Vec::<String>::new()));
        let observed = operations.clone();
        let router: TestServiceRouter = Arc::new(
            move |_, _, capability, _, _, operation, payload| match (capability, operation) {
                ("bmux.theme.write", "current") => {
                    encode_service_message(&control_contract::theme_control_v1::Snapshot {
                        revision: 0,
                        selection: ThemeSelection::Configured,
                    })
                }
                ("bmux.theme.write", "begin-preview") => {
                    observed.lock().expect("operations").push(operation.into());
                    encode_service_message(&Ok::<u64, String>(7))
                }
                ("bmux.theme.write", "preview") => {
                    observed.lock().expect("operations").push(operation.into());
                    encode_service_message(&Ok::<(), String>(()))
                }
                // The picker's heartbeat ticks at once, then every five seconds: whether
                // its first tick finds the preview begun is a race, so a renewal is
                // answered but not one of the operations the test expects.
                ("bmux.theme.write", "renew-preview") => {
                    let request: control_contract::theme_control_v1::client::RenewPreviewRequest =
                        decode_service_message(&payload).expect("request");
                    assert_eq!(request.token, 7, "renewed another preview");
                    encode_service_message(&Ok::<(), String>(()))
                }
                ("bmux.theme.write", "cancel-preview") => {
                    let request: control_contract::theme_control_v1::client::CancelPreviewRequest =
                        decode_service_message(&payload).expect("request");
                    observed
                        .lock()
                        .expect("operations")
                        .push(format!("cancel-preview {}", request.token));
                    encode_service_message(&Ok::<(), String>(()))
                }
                ("bmux.storage", "get") => {
                    encode_service_message(&StorageGetResponse { value: None })
                }
                _ => encode_service_message(&()),
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let (ports, mut prompts, _frontend) = picker_ports();
        let pending = PendingRestores::default();
        let instance_tasks = bmux_plugin_runtime::background::BackgroundTasks::new();
        let inputs = PickerInputs::gather(&picker_context()).expect("inputs");
        let mut picker = Box::pin(instance_tasks.scoped(run_theme_picker_with(
            inputs,
            PickerTransport::Context(Box::new(picker_context())),
            ports,
            pending.clone(),
        )));
        // The user moves to a theme: the picker begins and shows a preview,
        // then waits for the next prompt event.
        let request = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::select! {
                () = picker.as_mut() => panic!("the picker ended before its prompt"),
                request = prompts.recv() => request.expect("prompt"),
            }
        })
        .await
        .expect("prompt opens");
        request
            .emit(PromptEvent::SelectionChanged {
                index: 1,
                value: "preset:cyberpunk".into(),
            })
            .expect("event");
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::select! {
                () = picker.as_mut() => panic!("the picker ended mid-preview"),
                () = async {
                    while operations.lock().expect("operations").len() < 2 {
                        bmux_plugin_sdk::rt::yield_now().await;
                    }
                } => {}
            }
        })
        .await
        .expect("preview shown");
        // Teardown: the instance scope closes, then its tasks are aborted.
        instance_tasks.cancel().expect("close instance scope");
        {
            let _scope = instance_tasks.enter();
            drop(picker);
        }
        for _ in 0..8 {
            bmux_plugin_sdk::rt::yield_now().await;
        }
        assert_eq!(
            &*operations.lock().expect("operations"),
            &["begin-preview", "preview"],
            "the aborted picker cannot restore its preview itself"
        );
        // The kept instance's deactivation.
        pending.restore_all().await;
        pending.restore_all().await;
        assert_eq!(
            &*operations.lock().expect("operations"),
            &["begin-preview", "preview", "cancel-preview 7"]
        );
        drop(request);
    }

    #[switchy_async::test]
    #[serial_test::serial(theme_prompt_host)]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn picker_delegates_failed_selection_to_control_authority() {
        let applied = Arc::new(Mutex::new(Vec::<String>::new()));
        let observed = applied.clone();
        let router: TestServiceRouter =
            Arc::new(move |_, _, capability, _, _, operation, payload| {
                match (capability, operation) {
                    ("bmux.theme.write", "current") => {
                        encode_service_message(&control_contract::theme_control_v1::Snapshot {
                            revision: 0,
                            selection: ThemeSelection::Preset {
                                name: "hacker".into(),
                            },
                        })
                    }
                    ("bmux.theme.write", "select") => {
                        let request: control_contract::theme_control_v1::client::SelectRequest =
                            decode_service_message(&payload).expect("selection request");
                        assert_eq!(request.expected_revision, 0);
                        assert_eq!(
                            request.selection,
                            ThemeSelection::Preset {
                                name: "minimal".into()
                            }
                        );
                        observed.lock().expect("calls").push("select".into());
                        encode_service_message(&Err::<
                            control_contract::theme_control_v1::Snapshot,
                            String,
                        >("storage failure".into()))
                    }
                    ("bmux.storage", "get") => encode_service_message(&StorageGetResponse {
                        value: Some(b"hacker".to_vec()),
                    }),
                    ("bmux.storage", "set") => Err(bmux_plugin_sdk::PluginError::InvalidPluginId {
                        id: "injected storage failure".into(),
                    }),
                    ("bmux.decoration.write", "apply-view-theme-extension") => {
                        let request: ApplyThemeExtensionArgs =
                            decode_service_message(&payload).expect("extension");
                        observed.lock().expect("applied").push(request.toml);
                        encode_service_message(&Ok::<
                            (),
                            bmux_decoration_plugin_api::decoration_state::ValidationResult,
                        >(()))
                    }
                    _ => encode_service_message(&()),
                }
            });
        let _router = install_test_service_router(checked_test_router(router));
        let (ports, mut prompts, _frontend) = picker_ports();
        let mut context = picker_context();
        context.settings = Some(
            bmux_toml::from_str("persistence = 'persist_between_connects'").expect("settings"),
        );
        let host = async {
            let request = prompts.recv().await.expect("prompt");
            request
                .respond(PromptResponse::Submitted(PromptValue::Single(
                    "preset:minimal".into(),
                )))
                .expect("response");
        };
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::join!(run_theme_picker(context, ports), host);
        })
        .await
        .expect("picker and selected prompt host must settle");
        assert_eq!(&*applied.lock().expect("calls"), &["select"]);
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn typed_decoration_apply_surfaces_validation_failure() {
        let router: TestServiceRouter = Arc::new(|_, _, capability, _, interface, operation, _| {
            assert_eq!(capability, "bmux.decoration.write");
            assert_eq!(interface, "decoration-commands");
            assert_eq!(operation, "apply-view-theme-extension");
            encode_service_message(&Err::<(), _>(
                bmux_decoration_plugin_api::decoration_state::ValidationResult::Errors {
                    errors: vec![
                        bmux_decoration_plugin_api::decoration_state::ValidationError {
                            path: "script".into(),
                            message: "invalid Lua".into(),
                        },
                    ],
                },
            ))
        });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        let payload = encode_service_message(&ApplyThemeExtensionArgs {
            toml: String::new(),
            config_dir_candidates: Vec::new(),
        })
        .expect("encode");
        let error = execute_theme_extension_apply(
            &command_host(&picker_context()),
            "bmux.decoration.write",
            payload,
        )
        .now()
        .expect_err("validation must propagate");
        assert!(error.contains("invalid Lua"));
    }

    #[switchy_async::test]
    #[serial_test::serial(theme_prompt_host)]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn rejected_decoration_is_not_persisted_by_picker() {
        let writes = Arc::new(Mutex::new(0));
        let observed = writes.clone();
        let router: TestServiceRouter = Arc::new(
            move |_, _, capability, _, _, operation, _| match (capability, operation) {
                ("bmux.theme.write", "current") => {
                    encode_service_message(&control_contract::theme_control_v1::Snapshot {
                        revision: 0,
                        selection: ThemeSelection::Preset {
                            name: "hacker".into(),
                        },
                    })
                }
                ("bmux.storage", "get") => encode_service_message(&StorageGetResponse {
                    value: Some(b"hacker".to_vec()),
                }),
                ("bmux.storage", "set") => {
                    *observed.lock().expect("writes") += 1;
                    encode_service_message(&())
                }
                ("bmux.decoration.write", "apply-view-theme-extension") => {
                    encode_service_message(&Err::<(), _>(
                        bmux_decoration_plugin_api::decoration_state::ValidationResult::Errors {
                            errors: Vec::new(),
                        },
                    ))
                }
                _ => encode_service_message(&()),
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let (ports, mut prompts, _frontend) = picker_ports();
        let mut context = picker_context();
        context.settings = Some(
            bmux_toml::from_str("persistence = 'persist_between_connects'").expect("settings"),
        );
        let host = async {
            let request = prompts.recv().await.expect("prompt");
            request
                .respond(PromptResponse::Submitted(PromptValue::Single(
                    "preset:minimal".into(),
                )))
                .expect("response");
        };
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            switchy_async::join!(run_theme_picker(context, ports), host);
        })
        .await
        .expect("picker and selected prompt host must settle");
        assert_eq!(*writes.lock().expect("writes"), 0);
    }

    #[test]
    fn catalog_user_files_override_bundled_and_fallback_presets() {
        let primary = temp_theme_dir("catalog-primary");
        let fallback = temp_theme_dir("catalog-fallback");
        for (dir, color) in [(&primary, "#112233"), (&fallback, "#445566")] {
            switchy_fs::sync::create_dir_all(dir.join("themes")).expect("themes directory");
            switchy_fs::sync::write(
                dir.join("themes/hacker.toml"),
                format!("foreground = '{color}'"),
            )
            .expect("theme");
        }
        let catalog = load_theme_catalog(&[primary.clone(), fallback]);
        assert_eq!(
            theme_by_name(&catalog, "hacker")
                .expect("theme")
                .foreground
                .as_deref(),
            Some("#112233")
        );
        assert_eq!(
            catalog
                .iter()
                .filter(|entry| entry.name == "hacker")
                .count(),
            1
        );
        switchy_fs::sync::write(primary.join("themes/hacker.toml"), "invalid = [")
            .expect("invalid theme");
        let catalog = load_theme_catalog(&[primary]);
        assert!(theme_by_name(&catalog, "hacker").is_none());
        assert!(theme_by_name(&catalog, "minimal").is_some());
    }

    #[test]
    fn control_current_retains_selection_across_config_changes() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'hacker'").expect("settings"),
        ));
        context.request.service.interface_id = "theme-control-v1".to_string();
        context.request.operation = "current".to_string();
        let first = plugin.invoke_service(&context);
        assert!(first.error.is_none());
        context.settings = Some(bmux_toml::from_str("theme = 'minimal'").expect("settings"));
        let second = plugin.invoke_service(&context);
        assert!(second.error.is_none());
        assert_eq!(first.payload, second.payload);
        let state: control_contract::theme_control_v1::Snapshot =
            decode_service_message(&second.payload).expect("snapshot");
        assert_eq!(state.revision, 0);
        assert_eq!(state.selection, ThemeSelection::Configured);
    }

    #[test]
    fn stale_selection_revision_is_rejected_before_effects() {
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 4,
                    selection: ThemeSelection::Configured,
                },
                resolved: resolve_picker_value(
                    &load_theme_catalog(&[]),
                    CONFIGURED_SELECTION,
                    &ThemePluginSettings::default(),
                )
                .expect("theme"),
            })),
            ..ThemePlugin::default()
        };
        let result = plugin
            .select_live_theme(
                &host(&service_context(None)),
                3,
                ThemeSelection::Preset {
                    name: "hacker".into(),
                },
            )
            .now();
        assert_eq!(result.expect_err("stale revision"), "stale theme revision");
        assert_eq!(
            plugin
                .selection
                .try_lock()
                .expect("state")
                .as_ref()
                .expect("snapshot")
                .snapshot
                .revision,
            4
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn live_selection_failure_preserves_revision_and_resolved_theme() {
        let original = resolve_picker_value(
            &load_theme_catalog(&[]),
            CONFIGURED_SELECTION,
            &ThemePluginSettings::default(),
        )
        .expect("theme");
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 4,
                    selection: ThemeSelection::Configured,
                },
                resolved: original.clone(),
            })),
            ..ThemePlugin::default()
        };
        let router: TestServiceRouter = Arc::new(|_, _, capability, _, _, operation, _| {
            if capability == "bmux.decoration.write" && operation == "apply-view-theme-extension" {
                return Err(bmux_plugin_sdk::PluginError::InvalidPluginId {
                    id: "storage failure".into(),
                });
            }
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(router));
        let context = service_context(Some(
            bmux_toml::from_str("persistence = 'persist_between_connects'").expect("settings"),
        ));
        assert!(
            plugin
                .select_live_theme(
                    &host(&context),
                    4,
                    ThemeSelection::Preset {
                        name: "hacker".into()
                    }
                )
                .now()
                .is_err()
        );
        let live = plugin
            .selection
            .try_lock()
            .expect("state")
            .clone()
            .expect("live");
        assert_eq!(live.snapshot.revision, 4);
        assert_eq!(live.snapshot.selection, ThemeSelection::Configured);
        assert_eq!(live.resolved.appearance, original.appearance);
        assert_eq!(live.resolved.plugins, original.plugins);
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn refresh_keeps_selection_and_does_not_write_preference() {
        let dir = temp_theme_dir("refresh");
        let mut context = service_context(None);
        context.connection.config_dir = dir.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![context.connection.config_dir.clone()];
        let original = resolve_theme_picker_selection(
            &load_theme_catalog(&[]),
            "hacker",
            &ThemePluginSettings::default(),
        )
        .expect("original");
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 4,
                    selection: ThemeSelection::Preset {
                        name: "hacker".into(),
                    },
                },
                resolved: original,
            })),
            ..ThemePlugin::default()
        };
        switchy_fs::sync::create_dir_all(dir.join("themes")).expect("themes");
        switchy_fs::sync::write(dir.join("themes/hacker.toml"), "foreground = '#112233'")
            .expect("theme file");
        let router: TestServiceRouter = Arc::new(|_, _, capability, _, _, operation, _| {
            assert_ne!(
                capability, "bmux.storage",
                "refresh must not write preferences"
            );
            assert_eq!(operation, "apply-view-theme-extension");
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        let snapshot = plugin
            .refresh_live_theme(&host(&context), 4)
            .now()
            .expect("refresh");
        assert_eq!(snapshot.revision, 5);
        assert_eq!(
            snapshot.selection,
            ThemeSelection::Preset {
                name: "hacker".into()
            }
        );
        let live = plugin
            .selection
            .try_lock()
            .expect("state")
            .clone()
            .expect("live");
        assert_eq!(live.resolved.appearance.foreground, "#112233");
        assert!(plugin.refresh_live_theme(&host(&context), 4).now().is_err());
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn configured_refresh_reads_fallback_config_directory() {
        let primary = temp_theme_dir("refresh-primary");
        let fallback = temp_theme_dir("refresh-fallback");
        switchy_fs::sync::write(fallback.join("bmux.toml"), "[plugins.settings.\"bmux.theme\"]\nappearance_themes = ['hacker']\ncomponent_themes = ['minimal']\n").expect("config");
        let mut context = service_context(None);
        context.connection.config_dir = primary.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![
            context.connection.config_dir.clone(),
            fallback.to_string_lossy().into_owned(),
        ];
        let original = resolve_picker_value(
            &load_theme_catalog(&[]),
            CONFIGURED_SELECTION,
            &ThemePluginSettings::default(),
        )
        .expect("original");
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 1,
                    selection: ThemeSelection::Configured,
                },
                resolved: original,
            })),
            ..ThemePlugin::default()
        };
        let router: TestServiceRouter = Arc::new(|_, _, capability, _, _, _, _| {
            assert_eq!(capability, "bmux.decoration.write");
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        plugin
            .refresh_live_theme(&host(&context), 1)
            .now()
            .expect("refresh fallback");
        let live = plugin
            .selection
            .try_lock()
            .expect("state")
            .clone()
            .expect("live");
        assert_eq!(live.resolved.appearance.foreground, "#39ff14");
        assert_eq!(live.snapshot.selection, ThemeSelection::Configured);
        assert_eq!(
            plugin
                .current_settings(&host(&context))
                .expect("refreshed settings")
                .appearance_themes,
            vec!["hacker"]
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type; this test cannot shrink it.
    fn preview_rejects_foreign_owner_and_competing_mutations() {
        let _checkpoint =
            install_test_service_router(checked_test_router(Arc::new(|_, _, _, _, _, _, _| {
                encode_service_message(&Ok::<(), String>(()))
            })));
        let plugin = ThemePlugin::default();
        let mut context = service_context(None);
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_none());
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("preview");
        assert!(plugin.begin_preview(&host(&context), 0).now().is_err());
        assert!(
            plugin
                .select_live_theme(&host(&context), 0, ThemeSelection::Configured)
                .now()
                .is_err()
        );
        assert!(plugin.refresh_live_theme(&host(&context), 0).now().is_err());
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000002"
                .parse()
                .expect("uuid"),
        );
        assert!(plugin.cancel_preview(&host(&context), token).now().is_err());
        assert!(
            plugin
                .preview_theme(&host(&context), token, &ThemeSelection::Configured)
                .now()
                .is_err()
        );
        assert!(plugin.preview.try_lock().expect("preview state").is_some());
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn preview_confirmation_commits_once_and_releases_owner() {
        let _checkpoint =
            install_test_service_router(checked_test_router(Arc::new(|_, _, _, _, _, _, _| {
                encode_service_message(&Ok::<(), String>(()))
            })));
        let plugin = ThemePlugin::default();
        let mut context = service_context(None);
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_none());
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("preview");
        let router: TestServiceRouter = Arc::new(|_, _, capability, _, _, _, _| {
            assert_eq!(capability, "bmux.decoration.write");
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        let choice = ThemeSelection::Preset {
            name: "hacker".into(),
        };
        plugin
            .preview_theme(&host(&context), token, &choice)
            .now()
            .expect("preview theme");
        assert_eq!(
            plugin
                .selection
                .try_lock()
                .expect("state")
                .as_ref()
                .expect("live")
                .snapshot
                .revision,
            0
        );
        let committed = plugin
            .confirm_preview(&host(&context), token, choice.clone())
            .now()
            .expect("confirm");
        assert_eq!(committed.selection, choice);
        assert_eq!(committed.revision, 1);
        assert!(plugin.preview.try_lock().expect("preview").is_none());
        assert!(
            plugin
                .confirm_preview(&host(&context), token, choice)
                .now()
                .is_err()
        );
        assert!(plugin.cancel_preview(&host(&context), token).now().is_err());
    }

    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn dropped_picker_guard_cancels_owned_preview() {
        let cancelled = Arc::new(Mutex::new(Vec::new()));
        let observed = cancelled.clone();
        let router: TestServiceRouter =
            Arc::new(move |_, _, capability, _, interface, operation, payload| {
                assert_eq!(capability, "bmux.theme.write");
                assert_eq!(interface, "theme-control-v1");
                assert_eq!(operation, "cancel-preview");
                let request: control_contract::theme_control_v1::client::CancelPreviewRequest =
                    decode_service_message(&payload).expect("request");
                observed.lock().expect("cancelled").push(request.token);
                encode_service_message(&Ok::<(), String>(()))
            });
        let _router = install_test_service_router(checked_test_router(router));
        drop(PickerPreviewGuard {
            transport: PickerTransport::Context(Box::new(picker_context())),
            token: Some(7),
            pending: PendingRestores::default(),
        });
        drop(PickerPreviewGuard {
            transport: PickerTransport::Context(Box::new(picker_context())),
            token: None,
            pending: PendingRestores::default(),
        });
        // Cleanup runs as a task on this runtime once the test yields.
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            while cancelled.lock().expect("cancelled").is_empty() {
                bmux_plugin_sdk::rt::yield_now().await;
            }
        })
        .await
        .expect("cleanup ran");
        assert_eq!(&*cancelled.lock().expect("cancelled"), &[7]);
    }

    /// The stack has to be the window's when it hears that a look of it is off.
    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn a_window_is_told_about_late_effects_after_the_look_is_kept() {
        use bmux_shaders_plugin_api::shaders_late_types::SlowAnswer;
        use bmux_shaders_plugin_api::shaders_late_v1::client::AnswerRequest;
        let window = switchy_uuid::Uuid::from_u128(7);
        for refused in [false, true] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let observed = calls.clone();
            let router: TestServiceRouter =
                Arc::new(move |_, _, _, _, interface, operation, payload| {
                    let call = format!("{interface} {operation}");
                    observed.lock().expect("calls").push(call);
                    if interface == "appearance-v3" {
                        return encode_service_message(&if refused {
                            Err("no".to_owned())
                        } else {
                            Ok(control_contract::theme_control_v1::Snapshot {
                                revision: 1,
                                selection: ThemeSelection::Configured,
                            })
                        });
                    }
                    let request: AnswerRequest = decode_service_message(&payload).expect("request");
                    assert_eq!(request.window, Some(window));
                    assert_eq!(request.shader, "crt@window");
                    assert_eq!((request.target, request.answer), (None, SlowAnswer::Off));
                    encode_service_message(&Ok::<(), String>(()))
                });
            let _router = install_test_service_router(checked_test_router(router));
            let mut control = PickerControl {
                transport: PickerTransport::Context(Box::new(picker_context())),
            };
            let answers = vec![("crt@window".to_owned(), SlowAnswer::Off)];
            let look = panel::Look::default();
            let kept = panel::keep_and_tell(
                &mut control,
                panel::Server::Whole,
                3,
                &look,
                Some((window, answers)),
            )
            .await;
            assert_eq!(kept.expect("an answer").is_err(), refused);
            let keep = "appearance-v3 keep";
            let told: &[&str] = if refused {
                &[keep]
            } else {
                &[keep, "shaders-late-v1 answer"]
            };
            assert_eq!(*calls.lock().expect("calls"), told);
        }
    }

    /// The bmux server goes on when bmux is updated: what it can do goes on working in new windows.
    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn a_window_shows_and_keeps_looks_on_an_older_server() {
        use bmux_snapshot_plugin_api::snapshot_types::{SnapshotError, SnapshotStatusPayload};
        use control_contract::theme_control_v1::Snapshot;
        use control_contract::{appearance_v1, appearance_v2};
        use panel::server::{self, Server};
        let snapshot = Snapshot {
            revision: 4,
            selection: ThemeSelection::Preset {
                name: "hacker".to_owned(),
            },
        };
        for (kind, expected) in [
            (
                Server::Borders,
                &["appearance-v1 show", "appearance-v1 keep"][..],
            ),
            (
                Server::Themes,
                &[
                    "theme-control-v1 preview",
                    "theme-control-v1 confirm-preview",
                    "theme-control-v1 current-default",
                    "theme-control-v1 select-default",
                ],
            ),
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let observed = calls.clone();
            let now = snapshot.clone();
            let router: TestServiceRouter = Arc::new(move |_, _, _, _, interface, operation, _| {
                let call = format!("{interface} {operation}");
                let known = match (interface, operation) {
                    ("appearance-v1", _) if kind == Server::Themes => None,
                    ("appearance-v1", "window") => Some(encode_service_message(&Ok::<_, String>(
                        appearance_v1::Window {
                            id: "one".to_owned(),
                            window_only: true,
                            selection: now.selection.clone(),
                            changes: server::borders_only(&appearance_v2::Changes::default()),
                        },
                    ))),
                    // It saves its tabs in the one case, and has nothing that would in the other.
                    ("snapshot-state", "status") if kind == Server::Themes => Some(
                        encode_service_message(&Ok::<_, SnapshotError>(SnapshotStatusPayload {
                            enabled: true,
                            path: None,
                            snapshot_exists: true,
                            last_write_epoch_ms: Some(1),
                            last_restore_epoch_ms: None,
                            last_restore_error: None,
                        })),
                    ),
                    ("appearance-v1", "show") | ("theme-control-v1", "preview") => {
                        Some(encode_service_message(&Ok::<(), String>(())))
                    }
                    ("theme-control-v1", "current" | "current-default") => {
                        Some(encode_service_message(&now))
                    }
                    ("appearance-v1", "keep")
                    | ("theme-control-v1", "confirm-preview" | "select-default") => {
                        Some(encode_service_message(&Ok::<_, String>(now.clone())))
                    }
                    _ => None,
                };
                let known = known.ok_or_else(|| {
                    // As the server says it.
                    bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "no checked BPDL provider registered for service route".to_owned(),
                    }
                })?;
                observed.lock().expect("calls").push(call);
                known
            });
            let _router = install_test_service_router(checked_test_router(router));
            let mut control = PickerControl {
                transport: PickerTransport::Context(Box::new(picker_context())),
            };
            let (window, found) = server::window(&mut control).await.expect("a window");
            assert_eq!(found, kind);
            assert_eq!(window.look.selection, snapshot.selection);
            let restart = server::restart(&mut control).await;
            let with_tabs = restart == server::RESTART_WITH_TABS;
            assert_eq!(with_tabs, kind == Server::Themes);
            if kind == Server::Themes {
                let inputs = PickerInputs {
                    settings: ThemePluginSettings::default(),
                    catalog: load_theme_catalog(&[]),
                    persisted: BTreeMap::new(),
                };
                let gallery = server::gallery(&mut control, kind, &inputs).await;
                let gallery = gallery.expect("a gallery");
                let names: Vec<_> = gallery.themes.iter().map(|theme| &*theme.name).collect();
                // Those of 17 December 2026: it cannot find any other.
                let known = [
                    "cyberpunk",
                    "default",
                    "hacker",
                    "minimal",
                    "performance",
                    "pong",
                    "pulse-border",
                    "rainbow-snake",
                    "tetris",
                ];
                assert_eq!(names, known);
                assert_eq!(gallery.current, snapshot);
            }
            calls.lock().expect("calls").clear();
            let look = panel::Look {
                theme: "hacker".to_owned(),
                ..panel::Look::default()
            };
            let shown = server::show(&mut control, kind, 3, &look).await;
            assert_eq!(shown, Ok(()));
            let kept = panel::keep_and_tell(&mut control, kind, 3, &look, None).await;
            assert_eq!(kept, Ok(Ok(())));
            assert_eq!(*calls.lock().expect("calls"), expected);
        }
    }

    /// An older server has no service for late effects: its windows draw theirs all the same.
    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn effects_are_known_where_nothing_is_said_about_late_ones() {
        use bmux_shaders_plugin_api::shaders_late_types::Late;
        use bmux_shaders_plugin_api::shaders_types::Report;
        for old in [false, true] {
            let router: TestServiceRouter =
                Arc::new(
                    move |_, _, _, _, interface, operation, _| match (interface, operation) {
                        ("shaders-watch-v1", "watch") => {
                            encode_service_message(&Some(Report::default()))
                        }
                        ("shaders-late-state-v1", "mine") if !old => {
                            encode_service_message(&Some(Late::default()))
                        }
                        _ => Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                            details: format!("no provider for service {interface}"),
                        }),
                    },
                );
            let _router = install_test_service_router(checked_test_router(router));
            let mut control = PickerControl {
                transport: PickerTransport::Context(Box::new(picker_context())),
            };
            let drawn = panel::drawn_since(&mut control, None).await;
            let late = (!old).then(Late::default);
            assert_eq!(drawn, Ok((Some(Report::default()), late)));
        }
    }

    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    async fn external_settings_form_comes_from_the_settings_provider_protocol() {
        use bmux_theme_plugin_api::theme_settings_form::client::BuildFormRequest;
        let router: TestServiceRouter = Arc::new(
            move |_, _, capability, kind, interface, operation, payload| {
                assert_eq!(
                    (capability, kind, interface, operation),
                    (
                        "bmux.theme.settings",
                        ServiceKind::Query,
                        "theme-settings-form",
                        "build-form"
                    )
                );
                let request: BuildFormRequest = decode_service_message(&payload).expect("request");
                assert_eq!(request.defaults, br#"{"enabled":true}"#);
                let form = bmux_plugin_sdk::PromptRequest::form("Performance Settings", Vec::new());
                encode_service_message(
                    &bmux_theme_plugin_api::SettingsForm::try_from(&form).expect("form encodes"),
                )
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        let mut control = PickerControl {
            transport: PickerTransport::Context(Box::new(picker_context())),
        };
        let defaults = ThemeSettingsPayload {
            json: br#"{"enabled":true}"#.to_vec(),
        };
        let form = build_external_settings_form(&mut control, &defaults)
            .await
            .expect("form");
        assert_eq!(
            serde_json::to_value(&form).expect("form")["title"],
            "Performance Settings"
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn failed_preview_restoration_blocks_authoritative_queries() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'hacker'").expect("settings"),
        ));
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_none());
        let checkpoint_router =
            install_test_service_router(checked_test_router(Arc::new(|_, _, _, _, _, _, _| {
                encode_service_message(&Ok::<(), String>(()))
            })));
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("preview");
        drop(checkpoint_router);
        let router: TestServiceRouter = Arc::new(|_, _, _, _, _, _, _| {
            encode_service_message(&Err::<(), _>(
                bmux_decoration_plugin_api::decoration_state::ValidationResult::Errors {
                    errors: Vec::new(),
                },
            ))
        });
        let _router = install_test_service_router(checked_test_router(router));
        assert!(plugin.cancel_preview(&host(&context), token).now().is_err());
        assert!(
            plugin
                .recovery_required
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
        );
        assert!(plugin.invoke_service(&context).error.is_some());
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn rejected_preview_restores_original_before_returning() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'hacker'").expect("settings"),
        ));
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_none());
        let checkpoint_router =
            install_test_service_router(checked_test_router(Arc::new(|_, _, _, _, _, _, _| {
                encode_service_message(&Ok::<(), String>(()))
            })));
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("begin");
        drop(checkpoint_router);
        let calls = Arc::new(Mutex::new(0));
        let observed = calls.clone();
        let router: TestServiceRouter = Arc::new(move |_, _, capability, _, _, operation, _| {
            assert_eq!(capability, "bmux.decoration.write");
            if operation == "restore-view-script-state" {
                *observed.lock().expect("count") += 1;
                return encode_service_message(&Ok::<(), String>(()));
            }
            let reject = {
                let mut count = observed.lock().expect("count");
                *count += 1;
                *count == 1
            };
            let result: Result<(), bmux_decoration_plugin_api::decoration_state::ValidationResult> =
                if reject {
                    Err(
                        bmux_decoration_plugin_api::decoration_state::ValidationResult::Errors {
                            errors: Vec::new(),
                        },
                    )
                } else {
                    Ok(())
                };
            encode_service_message(&result)
        });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        assert!(
            plugin
                .preview_theme(
                    &host(&context),
                    token,
                    &ThemeSelection::Preset {
                        name: "minimal".into()
                    }
                )
                .now()
                .is_err()
        );
        assert_eq!(*calls.lock().expect("count"), 2);
        assert!(plugin.preview.try_lock().expect("preview").is_none());
        assert!(
            !plugin
                .recovery_required
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
        );
        assert_eq!(
            active_runtime_appearance(&context)
                .expect("appearance")
                .foreground,
            "#39ff14"
        );
    }

    #[test]
    fn invalid_theme_settings_are_rejected_by_control_initialization() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("appearance_themes = 42").expect("valid TOML"),
        ));
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_some());
        assert!(plugin.selection.try_lock().expect("selection").is_none());
        assert!(try_parse_settings(Some(&bmux_toml::Value::String("bad".into()))).is_err());
        assert!(try_parse_settings(None).is_ok());
    }

    #[test]
    fn component_settings_mutation_rejects_stale_revision() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'performance'").expect("settings"),
        ));
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        assert!(plugin.invoke_service(&context).error.is_none());
        assert_eq!(
            plugin
                .set_component_settings(&host(&context), 7, "performance", b"{}")
                .now()
                .expect_err("stale"),
            "stale theme revision"
        );
        assert!(
            plugin
                .set_component_settings(&host(&context), 0, "unknown", b"{}")
                .now()
                .is_err()
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn authoritative_resolution_rejects_corrupt_component_settings() {
        let mut catalog = load_theme_catalog(&[]);
        let mut theme = performance_theme_with_component();
        theme
            .settings
            .providers
            .insert("performance".into(), performance_settings_provider());
        theme.settings.component_settings.insert(
            "performance".into(),
            ThemeComponentSettingsSpec {
                components: vec!["performance.border".into()],
            },
        );
        upsert_theme_catalog_entry(&mut catalog, "performance".into(), theme);
        let router: TestServiceRouter = Arc::new(|_, _, _, _, _, _, _| {
            encode_service_message(&StorageGetResponse {
                value: Some(b"not json".to_vec()),
            })
        });
        let _router = install_test_service_router(checked_test_router(router));
        let result = resolve_live_selection(
            &service_context(None),
            &catalog,
            &ThemeSelection::Preset {
                name: "performance".into(),
            },
            &ThemePluginSettings::default(),
        );
        assert!(result.is_err());
        assert!(
            resolve_live_selection(
                &service_context(None),
                &load_theme_catalog(&[]),
                &ThemeSelection::Configured,
                &ThemePluginSettings::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn scoped_theme_settings_probe_fallback_and_reject_invalid_values() {
        let primary = temp_theme_dir("scope-primary");
        let fallback = temp_theme_dir("scope-fallback");
        let mut context = service_context(None);
        context.connection.config_dir = primary.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![
            context.connection.config_dir.clone(),
            fallback.to_string_lossy().into_owned(),
        ];
        let path = fallback.join("bmux.toml");
        switchy_fs::sync::write(
            &path,
            "[plugins.settings.\"bmux.theme\"]\ntheme = 'hacker'\n",
        )
        .expect("config");
        let target = ConfigScopeTarget {
            name: "pane".into(),
            attributes: BTreeMap::new(),
        };
        let settings =
            scoped_theme_settings_for_target(&context, target.clone()).expect("fallback");
        assert_eq!(settings.theme.as_deref(), Some("hacker"));
        switchy_fs::sync::write(&path, "[plugins.settings.\"bmux.theme\"]\nthemes = 42\n")
            .expect("invalid settings");
        assert!(scoped_theme_settings_for_target(&context, target).is_err());
    }

    #[test]
    fn scoped_theme_load_preserves_process_cli_override() {
        let dir = temp_theme_dir("process-cli");
        let primary = dir.join("bmux.toml");
        let overlay = dir.join("override.toml");
        switchy_fs::sync::write(
            &primary,
            "[plugins.settings.\"bmux.theme\"]\ntheme = 'minimal'\n",
        )
        .expect("primary");
        switchy_fs::sync::write(
            &overlay,
            "[plugins.settings.\"bmux.theme\"]\ntheme = 'hacker'\n",
        )
        .expect("overlay");
        let overrides = ConfigLoadOverrides {
            base_config_path: None,
            env_config_path: None,
            env_config_toml: None,
            cli_config_path: Some(overlay),
        };
        ProcessOverrides::with(overrides, || {
            let mut context = service_context(None);
            context.connection.config_dir = dir.to_string_lossy().into_owned();
            context.connection.config_dir_candidates = vec![context.connection.config_dir.clone()];
            let settings = scoped_theme_settings_for_target(
                &context,
                ConfigScopeTarget {
                    name: "pane".into(),
                    attributes: BTreeMap::new(),
                },
            )
            .expect("scoped settings");
            assert_eq!(settings.theme.as_deref(), Some("hacker"));
        });
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn component_settings_are_ephemeral_even_when_storage_is_unwritable() {
        let mut catalog = load_theme_catalog(&[]);
        let mut definition = performance_theme_with_component();
        definition
            .settings
            .providers
            .insert("performance".into(), performance_settings_provider());
        definition.settings.component_settings.insert(
            "performance".into(),
            ThemeComponentSettingsSpec {
                components: vec!["performance.border".into()],
            },
        );
        upsert_theme_catalog_entry(&mut catalog, "performance".into(), definition);
        let original = resolve_theme_picker_selection(
            &catalog,
            "performance",
            &ThemePluginSettings::default(),
        )
        .expect("theme");
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 4,
                    selection: ThemeSelection::Preset {
                        name: "performance".into(),
                    },
                },
                resolved: original.clone(),
            })),
            ..ThemePlugin::default()
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = calls.clone();
        let router: TestServiceRouter = Arc::new(move |_, _, capability, _, _, operation, _| {
            observed.lock().expect("calls").push(operation.to_string());
            if capability == "bmux.storage" {
                return Err(bmux_plugin_sdk::PluginError::InvalidPluginId {
                    id: "injected storage failure".into(),
                });
            }
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(router));
        let context = service_context(Some(
            bmux_toml::from_str("persistence = 'persist_between_connects'").expect("settings"),
        ));
        assert!(
            plugin
                .set_component_settings(&host(&context), 4, "performance", br#"{"color":"red"}"#)
                .now()
                .is_ok()
        );
        let live = plugin
            .selection
            .try_lock()
            .expect("state")
            .clone()
            .expect("live");
        assert_eq!(live.snapshot.revision, 5);
        assert_ne!(live.resolved.plugins, original.plugins);
        assert_eq!(
            &*calls.lock().expect("calls"),
            &["apply-view-theme-extension"]
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn invalid_refresh_preserves_retained_theme_without_side_effects() {
        let dir = temp_theme_dir("invalid-refresh");
        switchy_fs::sync::create_dir_all(dir.join("themes")).expect("themes");
        switchy_fs::sync::write(dir.join("themes/hacker.toml"), "foreground = [")
            .expect("broken theme");
        let original = resolve_theme_picker_selection(
            &load_theme_catalog(&[]),
            "hacker",
            &ThemePluginSettings::default(),
        )
        .expect("original");
        let plugin = ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 9,
                    selection: ThemeSelection::Preset {
                        name: "hacker".into(),
                    },
                },
                resolved: original.clone(),
            })),
            ..ThemePlugin::default()
        };
        let mut context = service_context(None);
        context.connection.config_dir = dir.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![context.connection.config_dir.clone()];
        let router: TestServiceRouter =
            Arc::new(|_, _, _, _, _, _, _| panic!("invalid refresh must not invoke services"));
        let _router = install_test_service_router(checked_test_router(router));
        assert!(plugin.refresh_live_theme(&host(&context), 9).now().is_err());
        let retained = plugin
            .selection
            .try_lock()
            .expect("selection")
            .clone()
            .expect("live");
        assert_eq!(retained.snapshot.revision, 9);
        assert_eq!(retained.resolved.appearance, original.appearance);
        assert_eq!(retained.resolved.plugins, original.plugins);
        assert!(
            !plugin
                .recovery_required
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn restoring_undecorated_preview_clears_added_decoration_owner() {
        let original = resolve_picker_value(
            &load_theme_catalog(&[]),
            CONFIGURED_SELECTION,
            &ThemePluginSettings::default(),
        )
        .expect("default");
        assert!(!original.plugins.contains_key("bmux.decoration"));
        let _preview = ThemePreview {
            displayed: original.clone(),
            token: 1,
            owner: "owner".into(),
            original: LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision: 0,
                    selection: ThemeSelection::Configured,
                },
                resolved: original,
            },
            owners: BTreeSet::from(["bmux.decoration".into()]),
            expires_at: switchy_time::Instant::now(),
        };
        let calls = Arc::new(Mutex::new(0));
        let observed = calls.clone();
        let router: TestServiceRouter =
            Arc::new(move |_, _, capability, _, _, operation, payload| {
                assert_eq!(capability, "bmux.decoration.write");
                assert_eq!(operation, "restore-view-script-state");
                let request: () = decode_service_message(&payload).expect("request");
                assert_eq!(request, ());
                *observed.lock().expect("calls") += 1;
                encode_service_message(&Ok::<
                    (),
                    bmux_decoration_plugin_api::decoration_state::ValidationResult,
                >(()))
            });
        let _router = install_test_service_router(checked_test_router(plain_borders(router)));
        block(restore_preview_checkpoint(&host(&service_context(None)))).expect("restore");
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn committed_selection_is_not_reverted_after_checkpoint_disposal_failure() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'hacker'").expect("settings"),
        ));
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        let router: TestServiceRouter = Arc::new(|_, _, _, _, _, operation, _| {
            if operation == "discard-view-script-checkpoint" {
                return encode_service_message(&Err::<(), String>("disposal failure".into()));
            }
            if operation == "checkpoint-view-script-state" {
                return encode_service_message(&Ok::<(), String>(()));
            }
            encode_service_message(&Ok::<
                (),
                bmux_decoration_plugin_api::decoration_state::ValidationResult,
            >(()))
        });
        let _router = install_test_service_router(checked_test_router(router));
        assert!(plugin.invoke_service(&context).error.is_none());
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("begin");
        assert!(
            plugin
                .confirm_preview(
                    &host(&context),
                    token,
                    ThemeSelection::Preset {
                        name: "minimal".into()
                    }
                )
                .now()
                .is_err()
        );
        assert!(plugin.preview.try_lock().expect("preview").is_none());
        assert!(
            plugin
                .recovery_required
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
        );
        assert_eq!(
            plugin
                .selection
                .try_lock()
                .expect("state")
                .as_ref()
                .expect("live")
                .snapshot
                .revision,
            1
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn failed_confirmation_restores_checkpoint_and_releases_preview() {
        let plugin = ThemePlugin::default();
        let mut context = service_context(Some(
            bmux_toml::from_str("theme = 'hacker'\npersistence = 'persist_between_connects'")
                .expect("settings"),
        ));
        context.caller_client_id = Some(
            "00000000-0000-0000-0000-000000000001"
                .parse()
                .expect("uuid"),
        );
        context.request.service.interface_id = "theme-control-v1".into();
        context.request.operation = "current".into();
        let restored = Arc::new(Mutex::new(0));
        let observed = restored.clone();
        let router: TestServiceRouter = Arc::new(
            move |_, _, capability, _, _, operation, _| match (capability, operation) {
                ("bmux.storage", "get") => {
                    encode_service_message(&StorageGetResponse { value: None })
                }
                ("bmux.decoration.write", "apply-view-theme-extension") => {
                    Err(bmux_plugin_sdk::PluginError::InvalidPluginId {
                        id: "write failure".into(),
                    })
                }
                (_, "checkpoint-view-script-state") => {
                    encode_service_message(&Ok::<(), String>(()))
                }
                (_, "restore-view-script-state") => {
                    *observed.lock().expect("restored") += 1;
                    encode_service_message(&Ok::<(), String>(()))
                }
                _ => encode_service_message(&Ok::<
                    (),
                    bmux_decoration_plugin_api::decoration_state::ValidationResult,
                >(())),
            },
        );
        let _router = install_test_service_router(checked_test_router(router));
        assert!(plugin.invoke_service(&context).error.is_none());
        let token = plugin
            .begin_preview(&host(&context), 0)
            .now()
            .expect("begin");
        assert!(
            plugin
                .confirm_preview(
                    &host(&context),
                    token,
                    ThemeSelection::Preset {
                        name: "minimal".into()
                    }
                )
                .now()
                .is_err()
        );
        assert_eq!(*restored.lock().expect("restored"), 1);
        assert!(plugin.preview.try_lock().expect("preview").is_none());
        assert_eq!(
            plugin
                .selection
                .try_lock()
                .expect("state")
                .as_ref()
                .expect("live")
                .snapshot
                .revision,
            0
        );
    }

    /// A view displaying `theme` at `revision` (its snapshot names a preset;
    /// these tests read only the revision).
    fn view_displaying(theme: ResolvedTheme, revision: u64) -> ThemePlugin {
        ThemePlugin {
            selection: switchy_async::sync::Mutex::new(Some(LiveTheme {
                snapshot: control_contract::theme_control_v1::Snapshot {
                    revision,
                    selection: ThemeSelection::Preset {
                        name: "performance".into(),
                    },
                },
                resolved: theme,
            })),
            ..ThemePlugin::default()
        }
    }

    fn attached_context() -> NativeServiceContext {
        let mut context = service_context(None);
        context.caller_client_id = Some(switchy_uuid::Uuid::from_u128(0xA));
        context
    }

    fn bundled_performance_theme() -> ResolvedTheme {
        resolve_theme_picker_selection(
            &load_theme_catalog(&[]),
            "performance",
            &ThemePluginSettings::default(),
        )
        .expect("theme")
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn stale_external_form_has_no_provider_or_storage_effects() {
        let plugin = view_displaying(bundled_performance_theme(), 8);
        let router: TestServiceRouter =
            Arc::new(|_, _, _, _, _, _, _| panic!("stale form must not invoke services"));
        let _router = install_test_service_router(checked_test_router(router));
        assert_eq!(
            plugin
                .apply_external_form(&host(&attached_context()), 7, "performance", b"{}")
                .now()
                .expect_err("stale form"),
            "stale theme revision"
        );
        assert_eq!(
            plugin
                .selection
                .try_lock()
                .expect("state")
                .as_ref()
                .expect("live")
                .snapshot
                .revision,
            8
        );
        assert!(
            !plugin
                .recovery_required
                .load(switchy_thread::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // TestServiceRouter fixes the external error type.
    fn form_for_a_provider_that_is_not_external_is_rejected() {
        let mut theme = bundled_performance_theme();
        theme
            .settings
            .providers
            .get_mut("performance")
            .expect("provider")
            .external = false;
        let plugin = view_displaying(theme, 0);
        let router: TestServiceRouter =
            Arc::new(|_, _, _, _, _, _, _| panic!("a rejected form must not invoke services"));
        let _router = install_test_service_router(checked_test_router(router));
        let error = plugin
            .apply_external_form(&host(&attached_context()), 0, "performance", b"{}")
            .now()
            .expect_err("not external");
        assert!(
            error.contains("not an external settings provider"),
            "{error}"
        );
    }

    /// The settings-provider protocol and storage, served in the test: what
    /// was called (storage keys and settings included), and the one stored
    /// value.
    #[derive(Clone, Default)]
    struct ProviderFixture {
        calls: Arc<Mutex<Vec<String>>>,
        stored: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl ProviderFixture {
        fn record(&self, call: impl Into<String>) {
            self.calls.lock().expect("calls").push(call.into());
        }

        fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().expect("calls"))
        }

        #[allow(clippy::result_large_err)] // Test router signature is fixed by bmux_plugin test support.
        fn install(&self) -> bmux_plugin::test_support::TestServiceRouterGuard {
            use bmux_theme_plugin_api::theme_settings_commands::client::{
                ApplyFormRequest, SetSettingsRequest,
            };
            let fixture = self.clone();
            let router: TestServiceRouter =
                Arc::new(move |_, _, capability, _, interface, operation, payload| {
                    match (capability, interface, operation) {
                        ("bmux.storage", "storage-query/v1", "get") => {
                            let request: StorageGetRequest =
                                decode_service_message(&payload).expect("get");
                            fixture.record(format!("get {}", request.key.as_str()));
                            encode_service_message(&StorageGetResponse {
                                value: fixture.stored.lock().expect("stored").clone(),
                            })
                        }
                        ("bmux.storage", "storage-command/v1", "set") => {
                            let request: StorageSetRequest =
                                decode_service_message(&payload).expect("set");
                            fixture.record(format!(
                                "store {} {}",
                                request.key.as_str(),
                                String::from_utf8_lossy(&request.value)
                            ));
                            *fixture.stored.lock().expect("stored") = Some(request.value);
                            encode_service_message(&())
                        }
                        ("bmux.theme.settings", "theme-settings-commands", "set-settings") => {
                            let request: SetSettingsRequest =
                                decode_service_message(&payload).expect("settings");
                            fixture.record(format!(
                                "set-settings {}",
                                String::from_utf8_lossy(&request.settings)
                            ));
                            encode_service_message(&request.settings)
                        }
                        ("bmux.theme.settings", "theme-settings-commands", "apply-form") => {
                            let request: ApplyFormRequest =
                                decode_service_message(&payload).expect("form");
                            fixture.record(format!("apply-form {:?}", request.values));
                            encode_service_message(&br#"{"sample_interval_ms":3000}"#.to_vec())
                        }
                        ("bmux.theme.settings", "theme-settings-commands", "reset-settings") => {
                            fixture.record("reset-settings");
                            encode_service_message(&())
                        }
                        ("bmux.decoration.write", _, "apply-view-theme-extension") => {
                            encode_service_message(&Ok::<
                                (),
                                bmux_decoration_plugin_api::decoration_state::ValidationResult,
                            >(()))
                        }
                        other => panic!("unexpected service call: {other:?}"),
                    }
                });
            install_test_service_router(checked_test_router(plain_borders(router)))
        }
    }

    #[test]
    fn global_provider_settings_apply_with_the_first_view_and_reset_after_the_last() {
        let fixture = ProviderFixture::default();
        *fixture.stored.lock().expect("stored") = Some(br#"{"sample_interval_ms":2500}"#.to_vec());
        let _router = fixture.install();
        let services = routed_services(bmux_plugin::test_support::test_service_router());
        let providers = providers::ExternalProviders::default();
        let performance = bundled_performance_theme();
        let plain = resolve_theme_picker_selection(
            &load_theme_catalog(&[]),
            "minimal",
            &ThemePluginSettings::default(),
        )
        .expect("theme");
        let (first, second) = (
            switchy_uuid::Uuid::from_u128(1),
            switchy_uuid::Uuid::from_u128(2),
        );

        // The first view displaying the provider applies the stored settings.
        block(providers.sync(&services, Some(first), &performance)).expect("first");
        assert_eq!(
            fixture.take_calls(),
            [
                "get theme_settings.performance",
                r#"set-settings {"sample_interval_ms":2500}"#
            ]
        );
        // A second view finds them in effect.
        block(providers.sync(&services, Some(second), &performance)).expect("second");
        assert_eq!(fixture.take_calls(), Vec::<String>::new());

        // Either view's form edits the one stored value.
        let values = BTreeMap::from([(
            "sample_interval_ms".to_string(),
            bmux_theme_plugin_api::FormValue::Integer { value: 3_000 },
        )]);
        block(providers.apply_form(
            &services,
            second,
            &performance,
            "performance",
            values.clone(),
        ))
        .expect("form");
        let calls = fixture.take_calls();
        assert_eq!(calls[0], "get theme_settings.performance");
        assert!(calls[1].starts_with("apply-form"), "{calls:?}");
        assert_eq!(
            calls[2],
            r#"store theme_settings.performance {"sample_interval_ms":3000}"#
        );

        // The provider stays in effect while any view displays it ...
        block(providers.sync(&services, Some(first), &plain)).expect("first leaves");
        assert_eq!(fixture.take_calls(), Vec::<String>::new());
        // ... and a view not displaying it may not edit it.
        let refused =
            block(providers.apply_form(&services, first, &performance, "performance", values))
                .expect_err("not displayed");
        assert!(refused.contains("not in use by this view"), "{refused}");
        assert_eq!(fixture.take_calls(), Vec::<String>::new());

        // The last view leaving resets it; the stored settings apply again
        // when a view next displays it.
        block(providers.sync(&services, Some(second), &plain)).expect("second leaves");
        assert_eq!(fixture.take_calls(), ["reset-settings"]);
        block(providers.sync(&services, Some(first), &performance)).expect("first returns");
        assert_eq!(
            fixture.take_calls(),
            [
                "get theme_settings.performance",
                r#"set-settings {"sample_interval_ms":3000}"#
            ]
        );

        // A detached view releases what it displayed.
        block(providers.release(Some(&services), first)).expect("release");
        assert_eq!(fixture.take_calls(), ["reset-settings"]);
        block(providers.release(None, first)).expect("nothing left to release");
    }

    #[test]
    fn a_view_selecting_away_resets_its_provider_and_selecting_back_reapplies_its_form() {
        let fixture = ProviderFixture::default();
        let _router = fixture.install();
        let context = attached_context();
        let plugin = view_displaying(
            resolve_theme_picker_selection(
                &load_theme_catalog(&[]),
                "minimal",
                &ThemePluginSettings::default(),
            )
            .expect("theme"),
            0,
        );
        let performance = ThemeSelection::Preset {
            name: "performance".into(),
        };
        let minimal = ThemeSelection::Preset {
            name: "minimal".into(),
        };

        // Nothing stored: the provider keeps its defaults.
        plugin
            .select_live_theme(&host(&context), 0, performance.clone())
            .now()
            .expect("select performance");
        assert_eq!(fixture.take_calls(), ["get theme_settings.performance"]);

        let form = serde_json::to_vec(&BTreeMap::from([(
            "sample_interval_ms",
            bmux_plugin_sdk::PromptFormValue::Integer(3_000),
        )]))
        .expect("form");
        let snapshot = plugin
            .apply_external_form(&host(&context), 1, "performance", &form)
            .now()
            .expect("submit");
        assert_eq!(snapshot.revision, 2);
        let calls = fixture.take_calls();
        assert!(calls[1].starts_with("apply-form"), "{calls:?}");
        assert!(
            calls[2].starts_with("store theme_settings.performance"),
            "{calls:?}"
        );

        plugin
            .select_live_theme(&host(&context), 2, minimal)
            .now()
            .expect("select minimal");
        assert_eq!(fixture.take_calls(), ["reset-settings"]);
        plugin
            .select_live_theme(&host(&context), 3, performance)
            .now()
            .expect("select performance again");
        assert_eq!(
            fixture.take_calls(),
            [
                "get theme_settings.performance",
                r#"set-settings {"sample_interval_ms":3000}"#
            ]
        );
    }

    #[test]
    fn settings_providers_are_not_required_for_theme_activation() {
        let declaration: bmux_toml::Value =
            bmux_toml::from_str(crate::control_contract::PLUGIN_MANIFEST).expect("valid manifest");
        let names = |key: &str| -> Vec<String> {
            declaration
                .get(key)
                .and_then(bmux_toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(bmux_toml::Value::as_str)
                .map(str::to_string)
                .collect()
        };
        assert!(
            !names("required_capabilities")
                .iter()
                .any(|capability| capability.starts_with("bmux.performance")
                    || capability == "bmux.theme.settings")
        );
        assert!(names("optional_capabilities").contains(&"bmux.theme.settings".to_string()));
        assert!(!names("provided_capabilities").contains(&"bmux.theme.settings".to_string()));
    }

    #[switchy_async::test]
    async fn configured_performance_pulse_composition_has_complete_border_chrome() {
        use bmux_decoration_plugin::declaration::provides::decoration_commands::v1::DecorationCommands as _;
        let settings: ThemePluginSettings = bmux_toml::from_str(
            r#"
            appearance_themes = ["performance", "mode-aware"]
            component_themes = ["performance", "pulse-border"]
            [components."performance.border"]
            enabled = false
            [components."pulse.border"]
            below = ["performance.header"]
            [components."pulse.border".settings]
            color-source = "performance-colors-v1"
            heat-mode = "cpu-memory"
            memory-green-percent = "5"
            memory-yellow-percent = "15"
            memory-orange-percent = "30"
            memory-red-percent = "50"
            period-ms = "2000"
            smoothing-ms = "500"
            brightness-min = "0.6"
            brightness-max = "1"
            [component_targets]
            "performance.*" = { kind = "all-panes" }
        "#,
        )
        .expect("settings");
        let theme = resolve_picker_value(&load_theme_catalog(&[]), CONFIGURED_SELECTION, &settings)
            .expect("configured theme");
        let extension = &theme.plugins["bmux.decoration"];
        assert!(extension.get("unfocused").is_some());
        assert_eq!(
            extension["components"]["performance.border"]["enabled"].as_bool(),
            Some(false)
        );
        let plugin = bmux_decoration_plugin::DecorationPlugin::new();
        let call = decoration_call("bmux.theme", switchy_uuid::Uuid::from_u128(1));
        let result = plugin
            .apply_view_theme_extension(
                &call,
                bmux_toml::to_string(extension).expect("extension"),
                vec![],
            )
            .await
            .expect("decoration provider");
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn active_appearance_service_uses_declared_theme() {
        let plugin = ThemePlugin::default();
        let context = service_context(Some(bmux_toml::Value::Table(bmux_toml::Table::from_iter(
            [(
                "theme".to_string(),
                bmux_toml::Value::String("rainbow-snake".to_string()),
            )],
        ))));

        let response = plugin.invoke_service(&context);

        assert!(response.error.is_none(), "unexpected error: {response:?}");
        let appearance: RuntimeAppearance =
            decode_service_message(&response.payload).expect("appearance response should decode");
        assert_eq!(appearance.background, "#050510");
        assert_eq!(appearance.border.active, "#ffffff");
        assert!(appearance.modes.contains_key("normal"));
    }

    #[test]
    fn malformed_stored_selection_does_not_resolve_configured_appearance() {
        let _router = install_persisted_theme_router(Some(r#"{"version":1}"#));
        let context = service_context(Some(
            bmux_toml::from_str("persistence = 'persist_between_connects'").expect("settings"),
        ));
        assert!(configured_theme(&context).is_none());
        let response = ThemePlugin::default().invoke_service(&context);
        assert!(response.error.is_some());
    }

    #[test]
    fn configured_record_restores_declared_split_stacks() {
        let _router = install_persisted_theme_router(Some(r#"{"version":1,"preset":null}"#));
        let context = service_context(Some(
            bmux_toml::from_str(
                r#"
            persistence = "persist_between_connects"
            appearance_themes = ["performance", "mode-aware"]
            component_themes = ["performance", "pulse-border"]
        "#,
            )
            .expect("settings"),
        ));
        let active = configured_theme(&context).expect("configured selection");
        assert_ne!(active.source, ActiveThemeSource::Persisted);
        let settings = try_parse_settings(context.settings.as_ref()).expect("valid settings");
        let expected =
            resolve_picker_value(&load_theme_catalog(&[]), CONFIGURED_SELECTION, &settings)
                .expect("configured");
        assert_eq!(active.theme.plugins, expected.plugins);
        assert_eq!(active.theme.appearance, expected.appearance);
    }

    #[test]
    fn active_appearance_service_uses_persisted_theme_when_enabled() {
        let _router = install_persisted_theme_router(Some("hacker"));
        let plugin = ThemePlugin::default();
        let context = service_context(Some(bmux_toml::Value::Table(bmux_toml::Table::from_iter(
            [
                (
                    "theme".to_string(),
                    bmux_toml::Value::String("pulse-border".to_string()),
                ),
                (
                    "persistence".to_string(),
                    bmux_toml::Value::String("persist_between_connects".to_string()),
                ),
            ],
        ))));

        let response = plugin.invoke_service(&context);

        assert!(response.error.is_none(), "unexpected error: {response:?}");
        let appearance: RuntimeAppearance =
            decode_service_message(&response.payload).expect("appearance response should decode");
        assert_eq!(appearance.foreground, "#39ff14");
        assert_eq!(appearance.border.active, "#39ff14");
    }

    #[test]
    fn configured_theme_uses_persisted_plugin_extensions_when_enabled() {
        let _router = install_persisted_theme_router(Some("hacker"));
        let context = service_context(Some(bmux_toml::Value::Table(bmux_toml::Table::from_iter(
            [
                (
                    "theme".to_string(),
                    bmux_toml::Value::String("pulse-border".to_string()),
                ),
                (
                    "persistence".to_string(),
                    bmux_toml::Value::String("persist_between_connects".to_string()),
                ),
            ],
        ))));

        let active = configured_theme(&context).expect("active theme should resolve");

        assert_eq!(active.source, ActiveThemeSource::Persisted);
        assert_eq!(active.requested_name.as_deref(), Some("hacker"));
        let decoration = active
            .theme
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .expect("hacker decoration extension should resolve");
        assert!(decoration.get("script").is_none());
        assert_eq!(
            decoration
                .get("focused")
                .and_then(bmux_toml::Value::as_table)
                .and_then(|table| table.get("style"))
                .and_then(bmux_toml::Value::as_str),
            Some("thick"),
        );
    }

    #[test]
    fn explicit_theme_stack_allows_persisted_preset_override() {
        let _router = install_persisted_theme_router(Some("hacker"));
        let context = service_context(Some(bmux_toml::Value::Table(bmux_toml::Table::from_iter(
            [
                (
                    "themes".to_string(),
                    bmux_toml::Value::Array(vec![bmux_toml::Value::String(
                        "rainbow-snake".to_string(),
                    )]),
                ),
                (
                    "persistence".to_string(),
                    bmux_toml::Value::String("persist_between_connects".to_string()),
                ),
            ],
        ))));

        let active = configured_theme(&context).expect("active theme should resolve");

        assert_eq!(active.source, ActiveThemeSource::Persisted);
        assert_eq!(active.theme.appearance.foreground, "#39ff14");
    }

    #[test]
    fn persisted_preset_overrides_split_stacks() {
        let _router = install_persisted_theme_router(Some("hacker"));
        let settings = bmux_toml::from_str::<bmux_toml::Value>(
            r#"
            appearance_themes = ["performance", "mode-aware"]
            component_themes = ["performance", "pulse-border"]
            persistence = "persist_between_connects"
            "#,
        )
        .expect("valid settings");
        let context = service_context(Some(settings));
        let active = configured_theme(&context).expect("persisted preset should resolve");
        assert_eq!(active.source, ActiveThemeSource::Persisted);
        assert_eq!(active.theme.appearance.foreground, "#39ff14");
        let decoration = active
            .theme
            .plugins
            .get("bmux.decoration")
            .expect("decoration");
        assert!(decoration.get("components").is_none());
    }

    #[test]
    fn unknown_persisted_theme_falls_back_to_declared_theme() {
        let _router = install_persisted_theme_router(Some("missing-theme"));
        let context = service_context(Some(bmux_toml::Value::Table(bmux_toml::Table::from_iter(
            [
                (
                    "theme".to_string(),
                    bmux_toml::Value::String("pulse-border".to_string()),
                ),
                (
                    "persistence".to_string(),
                    bmux_toml::Value::String("persist_between_connects".to_string()),
                ),
            ],
        ))));

        let active = configured_theme(&context).expect("active theme should resolve");

        assert_eq!(active.source, ActiveThemeSource::Declared);
        assert_eq!(active.theme.appearance.foreground, "#e6ffe6");
    }

    #[test]
    fn startup_theme_extensions_use_persisted_theme_via_service_routing() {
        let applied = Arc::new(Mutex::new(Vec::new()));
        let _router =
            install_persisted_theme_extension_router(Some("hacker"), Arc::clone(&applied));
        let context = lifecycle_context(Some(bmux_toml::Value::Table(
            bmux_toml::Table::from_iter([
                (
                    "theme".to_string(),
                    bmux_toml::Value::String("pulse-border".to_string()),
                ),
                (
                    "persistence".to_string(),
                    bmux_toml::Value::String("persist_between_connects".to_string()),
                ),
            ]),
        )));

        apply_configured_theme_extensions(&ThemeHost {
            services: routed_services(bmux_plugin::test_support::test_service_router()),
            caller_client_id: None,
            settings: context.settings,
            connection: context.connection,
            look: crate::looks::Overrides::default(),
        })
        .now();

        let extension_toml = {
            let applied = applied.lock().expect("applied extensions lock should hold");
            assert_eq!(applied.len(), 1);
            applied[0].toml.clone()
        };
        let extension = bmux_toml::from_str::<bmux_toml::Value>(&extension_toml)
            .expect("extension toml should parse");
        let table = extension
            .as_table()
            .expect("extension should be a toml table");
        assert!(table.get("script").is_none());
        assert_eq!(
            table
                .get("focused")
                .and_then(bmux_toml::Value::as_table)
                .and_then(|focused| focused.get("style"))
                .and_then(bmux_toml::Value::as_str),
            Some("thick"),
        );
    }

    #[test]
    fn theme_stack_layers_are_additive() {
        let base: ThemeConfig = bmux_toml::from_str(
            r##"
            foreground = "#111111"
            background = "#222222"

            [status]
            foreground = "#333333"
            mode_indicator = "#444444"
            "##,
        )
        .expect("base theme parses");
        let overlay: ThemeConfig = bmux_toml::from_str(
            r##"
            cursor = "#555555"

            [status]
            mode_indicator = "#666666"

            [modes.normal.status]
            mode_indicator = "#777777"

            [modes.normal.content_effects.default_bg_wash]
            enabled = true
            scope = "cells"
            when_bg = "default"
            background_blend = { color = "#ff0000", amount = 0.16 }
            "##,
        )
        .expect("overlay theme parses");
        let catalog = vec![
            ThemeCatalogEntry {
                name: "base".to_string(),
                theme: base,
            },
            ThemeCatalogEntry {
                name: "overlay".to_string(),
                theme: overlay,
            },
        ];

        let resolved = resolve_theme_stack(&catalog, &["base".to_string(), "overlay".to_string()])
            .expect("stack resolves");

        assert_eq!(resolved.appearance.foreground, "#111111");
        assert_eq!(resolved.appearance.background, "#222222");
        assert_eq!(resolved.appearance.cursor, "#555555");
        assert_eq!(resolved.appearance.status.foreground, "#333333");
        assert_eq!(resolved.appearance.status.mode_indicator, "#666666");
        assert_eq!(
            resolved.appearance.for_mode("normal").status.mode_indicator,
            "#777777"
        );
        let normal = resolved.appearance.for_mode("normal");
        let effect = normal
            .content_effects
            .get("default_bg_wash")
            .expect("normal mode wash effect should resolve");
        assert!(effect.enabled);
        let blend = effect
            .background_blend
            .as_ref()
            .expect("background blend should resolve");
        assert_eq!(blend.color, "#ff0000");
        assert_eq!(blend.amount_permille, 160);
    }

    #[test]
    fn content_effect_layers_merge_by_name() {
        let lower: ThemeConfig = bmux_toml::from_str(
            r##"
            [content_effects.default_bg_wash]
            enabled = true
            scope = "cells"
            when_bg = "default"
            background_blend = { color = "#ff0000", amount = 0.16 }
            "##,
        )
        .expect("lower theme parses");
        let upper: ThemeConfig = bmux_toml::from_str(
            r"
            [content_effects.default_bg_wash]
            background_blend = { amount = 0.08 }
            ",
        )
        .expect("upper theme parses");
        let catalog = vec![
            ThemeCatalogEntry {
                name: "lower".to_string(),
                theme: lower,
            },
            ThemeCatalogEntry {
                name: "upper".to_string(),
                theme: upper,
            },
        ];

        let resolved = resolve_theme_stack(&catalog, &["lower".to_string(), "upper".to_string()])
            .expect("stack resolves");
        let effect = resolved
            .appearance
            .content_effects
            .get("default_bg_wash")
            .expect("effect should resolve");
        let blend = effect
            .background_blend
            .as_ref()
            .expect("background blend should resolve");

        assert_eq!(blend.color, "#ff0000");
        assert_eq!(blend.amount_permille, 80);
    }

    #[test]
    fn plugin_extensions_merge_deeply() {
        let lower: ThemeConfig = bmux_toml::from_str(
            r##"
            [plugins."bmux.decoration".focused]
            fg = "#111111"
            style = "rounded"
            "##,
        )
        .expect("lower theme parses");
        let upper: ThemeConfig = bmux_toml::from_str(
            r##"
            [plugins."bmux.decoration".focused]
            fg = "#222222"
            "##,
        )
        .expect("upper theme parses");
        let catalog = vec![
            ThemeCatalogEntry {
                name: "lower".to_string(),
                theme: lower,
            },
            ThemeCatalogEntry {
                name: "upper".to_string(),
                theme: upper,
            },
        ];

        let resolved = resolve_theme_stack(&catalog, &["lower".to_string(), "upper".to_string()])
            .expect("stack resolves");
        let extension = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(|value| value.as_table())
            .and_then(|table| table.get("focused"))
            .and_then(|value| value.as_table())
            .expect("focused extension exists");

        assert_eq!(
            extension.get("fg").and_then(bmux_toml::Value::as_str),
            Some("#222222")
        );
        assert_eq!(
            extension.get("style").and_then(bmux_toml::Value::as_str),
            Some("rounded")
        );
    }

    #[test]
    fn settings_components_apply_final_decoration_component_overrides() {
        let base: ThemeConfig = bmux_toml::from_str(
            r#"
            [plugins."bmux.decoration".components."performance.border"]
            script = "performance_header"

            [plugins."bmux.decoration".components.snake]
            script = "rainbow_snake"
            "#,
        )
        .expect("base theme parses");
        let catalog = vec![ThemeCatalogEntry {
            name: "base".to_string(),
            theme: base,
        }];
        let settings = ThemePluginSettings {
            components: BTreeMap::from([(
                "snake".to_string(),
                bmux_toml::Value::Table(bmux_toml::Table::from_iter([
                    (
                        "above".to_string(),
                        bmux_toml::Value::Array(vec![bmux_toml::Value::String(
                            "performance.border".to_string(),
                        )]),
                    ),
                    (
                        "below".to_string(),
                        bmux_toml::Value::Array(vec![bmux_toml::Value::String(
                            "performance.header".to_string(),
                        )]),
                    ),
                ])),
            )]),
            ..ThemePluginSettings::default()
        };

        let resolved =
            resolve_theme_stack_with_settings(&catalog, &["base".to_string()], &settings)
                .expect("stack resolves");
        let snake = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .and_then(|table| table.get("components"))
            .and_then(bmux_toml::Value::as_table)
            .and_then(|components| components.get("snake"))
            .and_then(bmux_toml::Value::as_table)
            .expect("snake component exists");

        assert_eq!(
            snake.get("script").and_then(bmux_toml::Value::as_str),
            Some("rainbow_snake")
        );
        assert_eq!(
            snake
                .get("above")
                .and_then(bmux_toml::Value::as_array)
                .and_then(|values| values.first())
                .and_then(bmux_toml::Value::as_str),
            Some("performance.border")
        );
        assert_eq!(
            snake
                .get("below")
                .and_then(bmux_toml::Value::as_array)
                .and_then(|values| values.first())
                .and_then(bmux_toml::Value::as_str),
            Some("performance.header")
        );
    }

    fn performance_theme_with_component() -> ThemeConfig {
        bmux_toml::from_str(
            r##"
            name = "performance"
            foreground = "#ffffff"

            [plugins."bmux.decoration".focused]
            bg = ""
            fg = "#ffaf00"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "thick"

            [plugins."bmux.decoration".unfocused]
            bg = ""
            fg = "#444444"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "single-line"

            [plugins."bmux.decoration".zoomed]
            bg = ""
            fg = "#ff5f5f"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "double"

            [plugins."bmux.decoration"]
            script = "performance_header"

            [plugins."bmux.decoration".script_access]
            state_channels = ["bmux.performance/metrics-state"]

            [plugins."bmux.decoration".badges]
            exited = "x"
            running = ">"

            [plugins."bmux.decoration".components."performance.border"]
            script = "performance_header"
            "##,
        )
        .expect("performance theme parses")
    }

    fn pong_theme_with_component() -> ThemeConfig {
        bmux_toml::from_str(
            r##"
            name = "pong"
            foreground = "#00ffff"

            [plugins."bmux.decoration".focused]
            bg = ""
            fg = "#ffffff"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "rounded"

            [plugins."bmux.decoration".components."pong.ball"]
            script = "pong"
            "##,
        )
        .expect("pong theme parses")
    }

    fn split_stack_catalog() -> Vec<ThemeCatalogEntry> {
        vec![
            ThemeCatalogEntry {
                name: "performance".to_string(),
                theme: performance_theme_with_component(),
            },
            ThemeCatalogEntry {
                name: "pong".to_string(),
                theme: pong_theme_with_component(),
            },
        ]
    }

    #[test]
    fn picker_selection_ignores_configured_split_theme_providers() {
        let selected_theme: ThemeConfig = bmux_toml::from_str(
            r##"
            name = "tetris"
            foreground = "#00ffff"

            [settings.providers.tetris]
            prompt_on_select = true
            storage_key = "theme_settings.tetris"

            [settings.component_settings.tetris]
            components = ["tetris.board"]

            [plugins."bmux.decoration".components."tetris.board"]
            script = "tetris"
            "##,
        )
        .expect("selected theme parses");
        let configured_component_theme: ThemeConfig = bmux_toml::from_str(
            r##"
            name = "performance"
            foreground = "#ffffff"

            [settings.providers.performance]
            prompt_on_select = true
            storage_key = "theme_settings.performance"

            [settings.component_settings.performance]
            components = ["performance.header"]

            [plugins."bmux.decoration".components."performance.header"]
            script = "performance_header"
            "##,
        )
        .expect("configured component theme parses");
        let catalog = vec![
            ThemeCatalogEntry {
                name: "mode-aware".to_string(),
                theme: ThemeConfig::default(),
            },
            ThemeCatalogEntry {
                name: "performance".to_string(),
                theme: configured_component_theme,
            },
            ThemeCatalogEntry {
                name: "tetris".to_string(),
                theme: selected_theme,
            },
        ];
        let settings = ThemePluginSettings {
            appearance_themes: vec!["performance".to_string()],
            component_themes: vec!["performance".to_string()],
            ..ThemePluginSettings::default()
        };

        let resolved = resolve_theme_picker_selection(&catalog, "tetris", &settings)
            .expect("picker selection resolves");

        assert!(resolved.settings.providers.contains_key("tetris"));
        assert!(!resolved.settings.providers.contains_key("performance"));
        let components = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .and_then(|decoration| decoration.get("components"))
            .and_then(bmux_toml::Value::as_table)
            .expect("selected theme components exist");
        assert!(components.contains_key("tetris.board"));
        assert!(!components.contains_key("performance.header"));
    }

    #[test]
    fn deprecated_pulse_demo_alias_resolves_without_duplicate_catalog_entry() {
        let catalog = load_theme_catalog(&[]);
        assert!(catalog.iter().any(|entry| entry.name == "pulse-border"));
        assert!(!catalog.iter().any(|entry| entry.name == "pulse-demo"));
        assert_eq!(
            theme_by_name(&catalog, "pulse-demo").unwrap().name,
            "pulse-border"
        );
        assert_eq!(
            selected_index(&catalog, "pulse-demo"),
            selected_index(&catalog, "pulse-border")
        );
        let legacy = resolve_theme_stack(&catalog, &["pulse-demo".to_string()]).unwrap();
        let renamed = resolve_theme_stack(&catalog, &["pulse-border".to_string()]).unwrap();
        assert_eq!(legacy.plugins, renamed.plugins);
        let mut catalog = catalog;
        upsert_theme_catalog_entry(
            &mut catalog,
            "pulse-demo".to_string(),
            ThemeConfig::default(),
        );
        assert_eq!(
            theme_by_name(&catalog, "pulse-demo").unwrap().name,
            "pulse-demo"
        );
    }

    #[test]
    fn performance_and_pulse_compose_without_competing_scripted_borders() {
        let catalog = vec![
            ThemeCatalogEntry {
                name: "performance".to_string(),
                theme: bmux_toml::from_str(include_str!("../assets/themes/performance.toml"))
                    .unwrap(),
            },
            ThemeCatalogEntry {
                name: "pulse-border".to_string(),
                theme: bmux_toml::from_str(include_str!("../assets/themes/pulse-border.toml"))
                    .unwrap(),
            },
        ];
        let settings: ThemePluginSettings = bmux_toml::from_str(
            r#"
            appearance_themes = ["performance"]
            component_themes = ["performance", "pulse-border"]
            [components."performance.border"]
            enabled = false
            [components."pulse.border"]
            below = ["performance.header"]
            [components."pulse.border".settings]
            color-source = "performance-colors-v1"
            heat-mode = "cpu-memory"
            smoothing-ms = "500"
        "#,
        )
        .unwrap();
        let resolved = resolve_theme_stack_with_settings(&catalog, &[], &settings).unwrap();
        let decoration = &resolved.plugins["bmux.decoration"];
        let components = &decoration["components"];
        assert_eq!(
            components["performance.border"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(components["pulse.border"]["script"].as_str(), Some("pulse"));
        assert_eq!(
            components["pulse.border"]["animation"]["hz"].as_integer(),
            Some(4),
            "clients breathe the border; ticks only ease its performance colour"
        );
        assert_eq!(
            components["pulse.border"]["settings"]["color-source"].as_str(),
            Some("performance-colors-v1")
        );
        assert_eq!(
            components["performance.header"]["script"].as_str(),
            Some("performance_header")
        );
        assert_eq!(
            decoration["script_access"]["state_channels"][0].as_str(),
            Some("bmux.performance/metrics-state")
        );
        assert!(components["performance.border"].get("animation").is_none());
    }

    #[test]
    fn split_stacks_keep_appearance_base_and_apply_component_targets() {
        let settings = ThemePluginSettings {
            appearance_themes: vec!["performance".to_string()],
            component_themes: vec!["performance".to_string(), "pong".to_string()],
            component_targets: BTreeMap::from([(
                "pong.*".to_string(),
                bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
                    "kind".to_string(),
                    bmux_toml::Value::String("unfocused-panes".to_string()),
                )])),
            )]),
            ..ThemePluginSettings::default()
        };
        let resolved = resolve_theme_stack_with_settings(
            &split_stack_catalog(),
            &["performance".to_string()],
            &settings,
        )
        .expect("split stack resolves");
        let decoration = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .expect("decoration extension exists");
        let components = decoration
            .get("components")
            .and_then(bmux_toml::Value::as_table)
            .expect("components exist");

        assert_eq!(resolved.appearance.foreground, "#ffffff");
        assert_eq!(
            decoration
                .get("focused")
                .and_then(bmux_toml::Value::as_table)
                .and_then(|focused| focused.get("style"))
                .and_then(bmux_toml::Value::as_str),
            Some("thick")
        );
        assert!(components.contains_key("performance.border"));
        assert_eq!(decoration.get("script"), None);
        assert_eq!(
            decoration
                .get("script_access")
                .and_then(bmux_toml::Value::as_table)
                .and_then(|access| access.get("state_channels"))
                .and_then(bmux_toml::Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            components
                .get("pong.ball")
                .and_then(bmux_toml::Value::as_table)
                .and_then(|component| component.get("target"))
                .and_then(bmux_toml::Value::as_table)
                .and_then(|target| target.get("kind"))
                .and_then(bmux_toml::Value::as_str),
            Some("unfocused-panes")
        );
    }

    #[test]
    fn split_stacks_strip_appearance_only_decoration_components() {
        let settings = ThemePluginSettings {
            appearance_themes: vec!["performance".to_string()],
            component_themes: vec!["pong".to_string()],
            ..ThemePluginSettings::default()
        };
        let resolved = resolve_theme_stack_with_settings(
            &split_stack_catalog(),
            &["performance".to_string()],
            &settings,
        )
        .expect("split stack resolves");
        let components = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .and_then(|decoration| decoration.get("components"))
            .and_then(bmux_toml::Value::as_table)
            .expect("component stack components exist");

        assert!(!components.contains_key("performance.border"));
        assert!(components.contains_key("pong.ball"));
    }

    #[test]
    fn builtin_component_settings_form_defaults_follow_declared_component_settings() {
        let theme: ThemeConfig = bmux_toml::from_str(
            r#"
            [settings.providers.pong]
            storage_key = "theme_settings.pong"

            [settings.component_settings.pong]
            components = ["pong.ball", "pong.paddles"]

            [[settings.forms.pong.fields]]
            default = false
            key = "content_bounce"
            label = "Bounce off terminal content"
            type = "bool"

            [plugins."bmux.decoration".components."pong.ball".settings]
            content_bounce = "true"

            [plugins."bmux.decoration".components."pong.paddles".settings]
            content_bounce = "true"
            "#,
        )
        .expect("theme parses");
        let catalog = vec![ThemeCatalogEntry {
            name: "pong".to_string(),
            theme,
        }];
        let resolved =
            resolve_theme_stack(&catalog, &["pong".to_string()]).expect("theme resolves");
        let provider = resolved
            .settings
            .providers
            .get("pong")
            .expect("provider exists");
        let context = lifecycle_context(None);
        let defaults = effective_theme_settings_payload(
            read_persisted_theme_settings(&context, "pong", provider),
            &resolved,
            "pong",
            &ThemePluginSettings::default(),
        );
        let form = resolved.settings.forms.get("pong").expect("form exists");
        let request = build_builtin_theme_settings_form("pong", form, &defaults);
        let bmux_plugin_sdk::PromptField::Form { sections, .. } = request.field else {
            panic!("settings prompt should be a form");
        };
        let field = sections
            .first()
            .and_then(|section| section.fields.first())
            .expect("form field exists");
        assert_eq!(field.id, "content_bounce");
        assert_eq!(
            field.kind,
            bmux_plugin_sdk::PromptFormFieldKind::Bool { default: true }
        );

        let settings = ThemePluginSettings {
            theme_settings: BTreeMap::from([(
                "pong".to_string(),
                bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
                    "content_bounce".to_string(),
                    bmux_toml::Value::Boolean(false),
                )])),
            )]),
            ..ThemePluginSettings::default()
        };
        let defaults = effective_theme_settings_payload(
            read_persisted_theme_settings(&context, "pong", provider),
            &resolved,
            "pong",
            &settings,
        );
        let request = build_builtin_theme_settings_form("pong", form, &defaults);
        let bmux_plugin_sdk::PromptField::Form { sections, .. } = request.field else {
            panic!("settings prompt should be a form");
        };
        let field = sections
            .first()
            .and_then(|section| section.fields.first())
            .expect("form field exists");
        assert_eq!(
            field.kind,
            bmux_plugin_sdk::PromptFormFieldKind::Bool { default: false }
        );
    }

    #[test]
    fn bundled_theme_settings_forms_open_with_their_declared_integer_defaults() {
        let catalog = load_theme_catalog(&[]);
        let context = lifecycle_context(None);
        let mut checked = BTreeMap::new();
        for entry in &catalog {
            let resolved = resolve_theme_stack(&catalog, std::slice::from_ref(&entry.name))
                .expect("bundled theme resolves");
            for (provider_id, form) in &resolved.settings.forms {
                let persisted = resolved
                    .settings
                    .providers
                    .get(provider_id)
                    .and_then(|provider| {
                        read_persisted_theme_settings(&context, provider_id, provider)
                    });
                let defaults = effective_theme_settings_payload(
                    persisted,
                    &resolved,
                    provider_id,
                    &ThemePluginSettings::default(),
                );
                let request = build_builtin_theme_settings_form(provider_id, form, &defaults);
                let bmux_plugin_sdk::PromptField::Form { sections, .. } = request.field else {
                    panic!("settings prompt should be a form");
                };
                for field in sections.iter().flat_map(|section| section.fields.iter()) {
                    let bmux_plugin_sdk::PromptFormFieldKind::Integer {
                        initial_value,
                        min,
                        max,
                    } = field.kind
                    else {
                        continue;
                    };
                    assert!(
                        min.is_none_or(|min| initial_value >= min)
                            && max.is_none_or(|max| initial_value <= max),
                        "{}/{}: initial value {initial_value} is outside {min:?}..={max:?}",
                        entry.name,
                        field.id,
                    );
                    checked.insert(format!("{provider_id}.{}", field.id), initial_value);
                }
            }
        }
        assert_eq!(checked.get("tetris.step_ms"), Some(&115));
        assert_eq!(checked.get("tetris.skill"), Some(&78));
        assert_eq!(checked.get("tetris.game_over_ms"), Some(&2200));
        assert_eq!(checked.get("pong.rally_ms"), Some(&5500));
    }

    #[test]
    fn theme_settings_can_override_declared_component_settings() {
        let theme: ThemeConfig = bmux_toml::from_str(
            r#"
            [settings.component_settings.pong]
            components = ["pong.ball", "pong.paddles"]

            [plugins."bmux.decoration".components."pong.ball"]
            script = "pong"

            [plugins."bmux.decoration".components."pong.ball".settings]
            rally_ms = "5500"
            "#,
        )
        .expect("theme parses");
        let catalog = vec![ThemeCatalogEntry {
            name: "pong".to_string(),
            theme,
        }];
        let settings = ThemePluginSettings {
            theme_settings: BTreeMap::from([(
                "pong".to_string(),
                bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
                    "rally_ms".to_string(),
                    bmux_toml::Value::Integer(8_000),
                )])),
            )]),
            ..ThemePluginSettings::default()
        };

        let resolved =
            resolve_theme_stack_with_settings(&catalog, &["pong".to_string()], &settings)
                .expect("theme resolves");
        let decoration = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .expect("decoration extension exists");
        let components = decoration
            .get("components")
            .and_then(bmux_toml::Value::as_table)
            .expect("components exist");
        for component_id in ["pong.ball", "pong.paddles"] {
            let rally_ms = components
                .get(component_id)
                .and_then(bmux_toml::Value::as_table)
                .and_then(|component| component.get("settings"))
                .and_then(bmux_toml::Value::as_table)
                .and_then(|settings| settings.get("rally_ms"))
                .and_then(bmux_toml::Value::as_str);
            assert_eq!(rally_ms, Some("8000"));
        }
    }

    #[test]
    fn decoration_component_extensions_merge_by_component_id() {
        let lower: ThemeConfig = bmux_toml::from_str(
            r#"
            [plugins."bmux.decoration".components."performance.header"]
            script = "performance_header"
            above = ["performance.border"]
            "#,
        )
        .expect("lower theme parses");
        let upper: ThemeConfig = bmux_toml::from_str(
            r#"
            [plugins."bmux.decoration".components."performance.header"]
            enabled = false
            below = ["snake.body"]
            "#,
        )
        .expect("upper theme parses");
        let catalog = vec![
            ThemeCatalogEntry {
                name: "lower".to_string(),
                theme: lower,
            },
            ThemeCatalogEntry {
                name: "upper".to_string(),
                theme: upper,
            },
        ];

        let resolved = resolve_theme_stack(&catalog, &["lower".to_string(), "upper".to_string()])
            .expect("stack resolves");
        let component = resolved
            .plugins
            .get("bmux.decoration")
            .and_then(bmux_toml::Value::as_table)
            .and_then(|table| table.get("components"))
            .and_then(bmux_toml::Value::as_table)
            .and_then(|components| components.get("performance.header"))
            .and_then(bmux_toml::Value::as_table)
            .expect("component extension exists");

        assert_eq!(
            component.get("script").and_then(bmux_toml::Value::as_str),
            Some("performance_header")
        );
        assert_eq!(
            component.get("enabled").and_then(bmux_toml::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            component
                .get("above")
                .and_then(bmux_toml::Value::as_array)
                .and_then(|values| values.first())
                .and_then(bmux_toml::Value::as_str),
            Some("performance.border")
        );
        assert_eq!(
            component
                .get("below")
                .and_then(bmux_toml::Value::as_array)
                .and_then(|values| values.first())
                .and_then(bmux_toml::Value::as_str),
            Some("snake.body")
        );
    }

    #[test]
    fn cwd_scoped_active_appearance_uses_local_theme_setting() {
        let root = temp_theme_dir("scope");
        let project = root.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(root.join("bmux.toml"), "").expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            r#"
            [plugins.settings."bmux.theme"]
            theme = "tetris"
            "#,
        )
        .expect("write local config");

        let mut context = service_context(None);
        context.connection.config_dir = root.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![root.to_string_lossy().into_owned()];

        let appearance =
            active_runtime_appearance_for_cwd(&context, project.to_string_lossy().as_ref())
                .expect("cwd-scoped appearance resolves");

        assert_eq!(appearance.foreground, "#d8e8ff");
        switchy_fs::sync::remove_dir_all(root).ok();
    }

    #[test]
    fn project_config_selects_themes_but_cannot_set_scripts_or_persistence() {
        let root = temp_theme_dir("scope-denied");
        let project = root.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(
            root.join("bmux.toml"),
            r#"
            [plugins.settings."bmux.theme".components."own.border"]
            script = "pulse"
            "#,
        )
        .expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            r#"
            [plugins.settings."bmux.theme"]
            theme = "tetris"
            persistence = "persist_between_connects"
            [plugins.settings."bmux.theme".theme_settings.performance]
            mode = "x"
            [plugins.settings."bmux.theme".components."own.border"]
            script = "/dev/zero"
            enabled = false
            [plugins.settings."bmux.theme".components."new.border"]
            script = "../outside.lua"
            above = ["own.border"]
            [[plugins.settings."bmux.theme".components."new.border".visual_adapters]]
            id = "a"
            adapter = "b"
            [bmux.scopes.pane.config.plugins.settings."bmux.theme".components."new.border"]
            script-access = { state-channels = [], event-channels = [], services = [] }
            "#,
        )
        .expect("write local config");
        let mut context = service_context(None);
        context.connection.config_dir = root.to_string_lossy().into_owned();
        context.connection.config_dir_candidates = vec![root.to_string_lossy().into_owned()];

        let settings = scoped_theme_settings_for_target(
            &context,
            ConfigScopeTarget::with_cwd("pane", &project),
        )
        .expect("scoped settings");

        assert_eq!(settings.theme.as_deref(), Some("tetris"));
        assert_eq!(settings.persistence, ThemePersistence::DeclaredOnConnect);
        assert!(settings.theme_settings.is_empty());
        let own = settings.components["own.border"].as_table().expect("table");
        assert_eq!(own["script"].as_str(), Some("pulse"));
        assert_eq!(own["enabled"].as_bool(), Some(false));
        let new = settings.components["new.border"].as_table().expect("table");
        assert!(new.get("script").is_none());
        assert!(new.get("visual_adapters").is_none());
        assert!(new.get("script-access").is_none());
        assert!(new.get("above").is_some());
        switchy_fs::sync::remove_dir_all(root).ok();
    }

    pub fn service_context(settings: Option<bmux_toml::Value>) -> NativeServiceContext {
        NativeServiceContext {
            plugin_id: "bmux.theme".to_string(),
            request: ServiceRequest {
                caller_plugin_id: "bmux.theme".to_string(),
                service: RegisteredService {
                    capability: HostScope::new("bmux.theme.read").expect("capability should parse"),
                    kind: ServiceKind::Query,
                    interface_id: "theme-state".to_string(),
                    provider: ProviderId::Plugin("bmux.theme".to_string()),
                },
                operation: "active-appearance".to_string(),
                payload: encode_service_message(&()).expect("unit payload should encode"),
            },
            required_capabilities: ["bmux.storage".to_string()].into(),
            provided_capabilities: ["bmux.theme.read".to_string()].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: ["bmux.theme".to_string()].into(),
            plugin_search_roots: [].into(),
            host: HostMetadata {
                product_name: "bmux".to_string(),
                product_version: "0.0.0-test".to_string(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_service_port: Some(selected_test_services()),
            host_kernel_bridge: None,
        }
    }

    fn lifecycle_context(settings: Option<bmux_toml::Value>) -> NativeLifecycleContext {
        NativeLifecycleContext {
            host_service_port: None,
            capabilities: bmux_plugin_sdk::definition::ActivationCapabilities::default(),
            plugin_id: "bmux.theme".to_string(),
            required_capabilities: vec![
                "bmux.storage".to_string(),
                "bmux.decoration.write".to_string(),
            ],
            provided_capabilities: vec![
                "bmux.theme.read".to_string(),
                "bmux.theme.write".to_string(),
                "bmux.theme.settings".to_string(),
            ],
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: vec!["bmux.theme".to_string(), "bmux.decoration".to_string()],
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            host: HostMetadata {
                product_name: "bmux".to_string(),
                product_version: "0.0.0-test".to_string(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings,
            plugin_settings_map: BTreeMap::new(),
            host_kernel_bridge: None,
        }
    }

    #[allow(clippy::result_large_err)] // Test router signature is fixed by bmux_plugin test support.
    fn install_persisted_theme_router(
        selected: Option<&'static str>,
    ) -> bmux_plugin::test_support::TestServiceRouterGuard {
        let router: TestServiceRouter = Arc::new(
            move |_caller_plugin_id,
                  _caller_client_id,
                  capability,
                  kind,
                  interface,
                  operation,
                  _payload| {
                assert_eq!(capability, "bmux.storage");
                assert_eq!(kind, ServiceKind::Query);
                assert_eq!(interface, "storage-query/v1");
                assert_eq!(operation, "get");
                encode_service_message(&StorageGetResponse {
                    value: selected.map(|value| value.as_bytes().to_vec()),
                })
            },
        );
        install_test_service_router(checked_test_router(router))
    }

    fn performance_settings_provider() -> ThemeSettingsProviderSpec {
        ThemeSettingsProviderSpec {
            modal_id: Some("performance-advanced-settings".to_string()),
            storage_key: Some("theme_settings.performance".to_string()),
            prompt_on_select: Some(true),
            external: true,
        }
    }

    #[test]
    fn a_provider_naming_the_retired_endpoint_tables_is_rejected() {
        let retired = serde_json::json!({
            "storage_key": "theme_settings.performance",
            "form": { "capability": "bmux.theme.settings" },
        });
        let error = serde_json::from_value::<ThemeSettingsProviderSpec>(retired)
            .expect_err("retired endpoint tables must not be silently ignored");
        assert!(error.to_string().contains("form"), "{error}");
        let external = serde_json::json!({ "external": true });
        assert!(
            serde_json::from_value::<ThemeSettingsProviderSpec>(external)
                .expect("external provider parses")
                .external
        );
    }

    #[allow(clippy::result_large_err)] // Test router signature is fixed by bmux_plugin test support.
    fn install_persisted_theme_extension_router(
        selected: Option<&'static str>,
        applied: Arc<Mutex<Vec<ApplyThemeExtensionArgs>>>,
    ) -> bmux_plugin::test_support::TestServiceRouterGuard {
        let router: TestServiceRouter = Arc::new(
            move |_caller_plugin_id,
                  _caller_client_id,
                  capability,
                  kind,
                  interface,
                  operation,
                  payload| {
                match (capability, kind, interface, operation) {
                    ("bmux.storage", ServiceKind::Query, "storage-query/v1", "get") => {
                        encode_service_message(&StorageGetResponse {
                            value: selected.map(|value| value.as_bytes().to_vec()),
                        })
                    }
                    (
                        "bmux.decoration.write",
                        ServiceKind::Command,
                        "decoration-commands",
                        "apply-view-theme-extension",
                    ) => {
                        let request: ApplyThemeExtensionArgs = decode_service_message(&payload)
                            .expect("theme extension payload should decode");
                        applied
                            .lock()
                            .expect("applied extensions lock should hold")
                            .push(request);
                        encode_service_message(&Ok::<
                            (),
                            bmux_decoration_plugin_api::decoration_state::ValidationResult,
                        >(()))
                    }
                    other => panic!("unexpected service call: {other:?}"),
                }
            },
        );
        install_test_service_router(checked_test_router(router))
    }
}

/// Select this runtime's event bus and recipient sink for each theme instance.
/// No explicit runtime binding falls back to a different host's registries.
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
#[must_use]
pub fn plugin_definition_with_runtime(
    events: std::sync::Arc<bmux_plugin::EventBus>,
    sink: std::sync::Arc<dyn bmux_plugin_sdk::WireEventSink>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<ThemePlugin>(
        crate::control_contract::PLUGIN_MANIFEST,
        crate::control_contract::SERVICE_CONTRACTS,
        move |_| Ok(ThemePlugin::with_runtime(events.clone(), sink.clone())),
    )
    .expect("embedded theme declaration must be valid")
}

bmux_plugin_sdk::plugin!(ThemePlugin, declaration = crate::control_contract);

#[cfg(test)]
mod embedded_declaration_identity_tests {
    #[test]
    fn definition_and_selected_manifest_have_one_identity() {
        let definition = super::plugin_definition();
        definition.validate().expect("definition validates");
        let embedded = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded declaration");
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(embedded).expect("valid manifest");
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        assert_eq!(definition.metadata.contracts, manifest.contracts);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );

        // Deterministic verifier fixtures, not claims about built executable bytes.
        // Real selected artifact hashing remains the loader's responsibility.
        let expected_digest = "a".repeat(64);
        let wrong_digest = "b".repeat(64);
        let pinned = format!("artifact_sha256 = \"{expected_digest}\"\n{embedded}");
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory
            .add_bundled_manifest(&pinned)
            .expect("inventory declaration");
        for role in &manifest.component_roles {
            let selected = inventory
                .select(&bmux_plugin::PluginSelectionRequest {
                    plugin_id: manifest.id.clone(),
                    role: *role,
                    preference: bmux_plugin::PluginCandidatePreference::Bundled,
                    plugin_api: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    native_abi: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    contracts: manifest.contracts.clone(),
                })
                .expect("select declared role and contracts");
            selected
                .validate_embedded_metadata(&definition.metadata, &expected_digest)
                .expect("selected declaration and embedded identity match");
            assert!(
                selected
                    .validate_embedded_metadata(&definition.metadata, &wrong_digest)
                    .is_err()
            );
            let mut conflicting = definition.metadata.clone();
            conflicting.version.push_str("-conflict");
            assert!(
                selected
                    .validate_embedded_metadata(&conflicting, &expected_digest)
                    .is_err()
            );
        }
    }
}
