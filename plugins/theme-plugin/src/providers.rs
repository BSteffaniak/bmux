//! External settings providers and the one value of settings each holds.
//!
//! An external provider (`external = true` in a theme's
//! `[settings.providers.<id>]`) is a plugin serving the theme plugin's
//! settings-provider protocol (`bmux_theme_plugin_api`). Its settings are
//! global: the provider holds one value for the whole server, not one per
//! attachment view. The theme plugin, whose views are per attachment,
//! therefore owns them as follows:
//!
//! - **One value, stored once.** The settings the provider answers a
//!   submitted form with (`apply-form`) are stored under the provider's
//!   storage key in the theme plugin's own storage, which is plugin wide,
//!   whatever the theme persistence setting: that setting governs which
//!   theme a view selects, not a provider's settings. Every view reads and
//!   edits this one value, and it outlives connections and restarts.
//!   Settings configured for the provider (`theme_settings.<id>` in the
//!   theme plugin's settings) stand in while none are stored.
//! - **In effect while displayed.** A provider is in use while at least one
//!   view displays a theme declaring it, selected or previewed. The first
//!   such view applies the stored settings (`set-settings`); views after it
//!   find them in effect. When the last one stops displaying it (it selects
//!   or previews another theme, detaches, or the plugin deactivates), the
//!   provider returns to its defaults (`reset-settings`), so no provider
//!   runs with settings that no view shows. The stored settings remain, and
//!   apply again when a view next displays a theme declaring the provider.
//! - **Edited by a view displaying it.** Only a view that displays the
//!   provider may submit its form; what it submits applies at once to every
//!   view displaying the provider.
//!
//! Transitions are serialized: the registry holds its lock across the
//! provider calls, so one view releasing a provider never resets it while
//! another claims it. Callers hold their view's own locks first, and the
//! provider calls never reach back into the theme plugin.
//!
//! A provider that also has `[settings.component_settings.<id>]` edits its
//! theme's components instead, and is not external here.

use super::{ResolvedTheme, ThemeSettingsPayload, ThemeSettingsProviderSpec, provider_storage_key};
use bmux_plugin::HostRuntimeApi;
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{PluginHostServices, StorageGetRequest, StorageKey, StorageSetRequest};
use bmux_theme_plugin_api::{FormValue, theme_settings_commands};
use std::collections::{BTreeMap, BTreeSet};

/// The largest settings object a provider's settings may encode to.
const MAX_SETTINGS_BYTES: usize = 65_536;

/// The external providers in use, each with the views displaying it. See
/// the module documentation for the semantics.
#[derive(Default)]
pub struct ExternalProviders {
    in_use: switchy_async::sync::Mutex<BTreeMap<String, BTreeSet<switchy_uuid::Uuid>>>,
}

/// An external provider a theme declares: its specification and the
/// settings configured for it.
struct Declared<'a> {
    spec: &'a ThemeSettingsProviderSpec,
    configured: Option<&'a ThemeSettingsPayload>,
}

/// The external providers `theme` declares, by provider id.
fn declared(theme: &ResolvedTheme) -> BTreeMap<&str, Declared<'_>> {
    theme
        .settings
        .providers
        .iter()
        .filter(|(id, spec)| is_external(theme, id, spec))
        .map(|(id, spec)| {
            (
                id.as_str(),
                Declared {
                    spec,
                    configured: theme.configured_provider_settings.get(id),
                },
            )
        })
        .collect()
}

/// Whether `theme` hands provider `id` to an external settings provider:
/// marked `external`, with no component settings of the theme's own.
pub fn is_external(theme: &ResolvedTheme, id: &str, spec: &ThemeSettingsProviderSpec) -> bool {
    spec.external && !theme.settings.component_settings.contains_key(id)
}

impl ExternalProviders {
    /// Make `view` display exactly the external providers `theme` declares:
    /// release the ones it no longer displays, then claim the new ones.
    ///
    /// A view displaying no theme with external providers needs no
    /// attachment, and changes nothing.
    ///
    /// # Errors
    /// A provider refused its settings or reset, or stored settings are
    /// unreadable. Claims made before the failure stand: the caller rolls
    /// back by syncing the view to the theme it displayed before.
    pub async fn sync(
        &self,
        services: &PluginHostServices,
        view: Option<switchy_uuid::Uuid>,
        theme: &ResolvedTheme,
    ) -> Result<(), String> {
        let wanted = declared(theme);
        let mut in_use = self.in_use.lock().await;
        let Some(view) = view else {
            return if wanted.is_empty() {
                Ok(())
            } else {
                Err("external settings providers require an attachment".into())
            };
        };
        let released: Vec<String> = in_use
            .iter()
            .filter(|(id, views)| views.contains(&view) && !wanted.contains_key(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in released {
            release_one(&mut in_use, services, &id, view).await?;
        }
        for (id, declared) in wanted {
            let views = in_use.get(id);
            if views.is_some_and(|views| views.contains(&view)) {
                continue;
            }
            if views.is_none_or(BTreeSet::is_empty)
                && let Some(settings) = settings_in_effect(services, id, &declared).await?
            {
                set_settings(services, id, settings).await?;
            }
            in_use.entry(id.to_string()).or_default().insert(view);
        }
        drop(in_use);
        Ok(())
    }

    /// Release every provider `view` displays: it detached or closed.
    /// `services` reach the providers; without them (no activation services)
    /// only a view displaying no provider releases.
    ///
    /// # Errors
    /// A provider whose last view this was refused its reset, or could not
    /// be reached.
    pub async fn release(
        &self,
        services: Option<&PluginHostServices>,
        view: switchy_uuid::Uuid,
    ) -> Result<(), String> {
        let mut in_use = self.in_use.lock().await;
        let held: Vec<String> = in_use
            .iter()
            .filter(|(_, views)| views.contains(&view))
            .map(|(id, _)| id.clone())
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        let services = services.ok_or("settings providers are unreachable without services")?;
        let mut failures = Vec::new();
        for id in held {
            if let Err(error) = release_one(&mut in_use, services, &id, view).await {
                failures.push(error);
            }
        }
        drop(in_use);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// Release every provider in use: the plugin is deactivating, and no
    /// view will display them any more.
    ///
    /// # Errors
    /// A provider refused its reset; the others were still reset.
    pub async fn release_all(&self, services: Option<&PluginHostServices>) -> Result<(), String> {
        let in_use = std::mem::take(&mut *self.in_use.lock().await);
        if in_use.is_empty() {
            return Ok(());
        }
        let services = services.ok_or("settings providers are unreachable without services")?;
        let mut failures = Vec::new();
        for id in in_use.keys() {
            if let Err(error) = reset_settings(services, id).await {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// Apply a form `view` submitted for provider `id`, which `theme` (the
    /// theme the view displays) declares, and store the settings the
    /// provider answers with.
    ///
    /// # Errors
    /// The view does not display the provider, the provider refused the
    /// form, or its answer could not be stored; in the last case the
    /// provider is returned to the settings in effect before.
    pub async fn apply_form(
        &self,
        services: &PluginHostServices,
        view: switchy_uuid::Uuid,
        theme: &ResolvedTheme,
        id: &str,
        values: BTreeMap<String, FormValue>,
    ) -> Result<(), String> {
        let wanted = declared(theme);
        let declared = wanted
            .get(id)
            .ok_or_else(|| format!("{id} is not an external settings provider"))?;
        let in_use = self.in_use.lock().await;
        if !in_use.get(id).is_some_and(|views| views.contains(&view)) {
            return Err(format!("settings provider {id} is not in use by this view"));
        }
        let previous = settings_in_effect(services, id, declared).await?;
        let answer = theme_settings_commands::client::apply_form(&mut services.clone(), values)
            .await
            .map_err(|error| format!("settings provider {id}: {error}"))?;
        let answer = settings_object(id, answer)?;
        let stored = write_stored(services, storage_key(id, declared.spec)?, answer).await;
        if let Err(error) = stored {
            let restored = match previous {
                Some(previous) => set_settings(services, id, previous).await,
                None => reset_settings(services, id).await,
            };
            return Err(match restored {
                Ok(()) => format!("settings for {id} could not be stored: {error}"),
                Err(restore) => format!(
                    "settings for {id} could not be stored: {error}; restoring them failed: {restore}"
                ),
            });
        }
        drop(in_use);
        Ok(())
    }
}

/// Remove `view` from provider `id`'s views, resetting the provider when it
/// was the last.
async fn release_one(
    in_use: &mut BTreeMap<String, BTreeSet<switchy_uuid::Uuid>>,
    services: &PluginHostServices,
    id: &str,
    view: switchy_uuid::Uuid,
) -> Result<(), String> {
    let Some(views) = in_use.get_mut(id) else {
        return Ok(());
    };
    views.remove(&view);
    if views.is_empty() {
        in_use.remove(id);
        reset_settings(services, id).await?;
    }
    Ok(())
}

/// The settings provider `id` runs with while in use: the stored ones, else
/// the configured ones.
async fn settings_in_effect(
    services: &PluginHostServices,
    id: &str,
    declared: &Declared<'_>,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(stored) = read_stored(services, storage_key(id, declared.spec)?).await? {
        return settings_object(id, stored)
            .map(Some)
            .map_err(|error| format!("stored {error}"));
    }
    Ok(declared
        .configured
        .map(|configured| configured.json.clone()))
}

/// `json`, once it is a settings object of a permitted size.
fn settings_object(id: &str, json: Vec<u8>) -> Result<Vec<u8>, String> {
    if json.len() > MAX_SETTINGS_BYTES {
        return Err(format!("settings for {id} exceed 64 KiB"));
    }
    match serde_json::from_slice::<serde_json::Value>(&json) {
        Ok(value) if value.is_object() => Ok(json),
        Ok(_) => Err(format!("settings for {id} must be an object")),
        Err(error) => Err(format!("settings for {id} are invalid: {error}")),
    }
}

fn storage_key(id: &str, spec: &ThemeSettingsProviderSpec) -> Result<StorageKey, String> {
    StorageKey::new(provider_storage_key(id, spec))
        .map_err(|error| format!("settings provider {id}: {error}"))
}

async fn set_settings(
    services: &PluginHostServices,
    id: &str,
    settings: Vec<u8>,
) -> Result<(), String> {
    theme_settings_commands::client::set_settings(&mut services.clone(), settings)
        .await
        .map(drop)
        .map_err(|error| format!("settings provider {id}: {error}"))
}

async fn reset_settings(services: &PluginHostServices, id: &str) -> Result<(), String> {
    theme_settings_commands::client::reset_settings(&mut services.clone())
        .await
        .map_err(|error| format!("settings provider {id}: {error}"))
}

// Storage is a synchronous host primitive; it runs on the blocking pool.
async fn read_stored(
    services: &PluginHostServices,
    key: StorageKey,
) -> Result<Option<Vec<u8>>, String> {
    let services = services.clone();
    author::blocking("theme-provider-settings-read", move || {
        services
            .storage_get(&StorageGetRequest::new(key))
            .map(|response| response.value)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn write_stored(
    services: &PluginHostServices,
    key: StorageKey,
    json: Vec<u8>,
) -> Result<(), String> {
    let services = services.clone();
    author::blocking("theme-provider-settings-write", move || {
        services
            .storage_set(&StorageSetRequest::new(key, json))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}
