#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Configuration management for bmux terminal multiplexer
//!
//! This crate provides configuration loading, validation, and management
//! for the bmux terminal multiplexer system.

use bmux_config_doc_derive::{ConfigDoc, ConfigDocEnum};
use bmux_event_models::Mode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use switchy_error_derive::Error;

pub mod application;
mod atomic_write;
mod check;
mod document_composition;
mod engine;
mod rebound;

#[cfg(test)]
mod compatibility_tests;
#[cfg(test)]
mod test_environment;

pub use application::{
    ApplicationConfiguration, ConfigDocument, ConfigEvaluationContext, ConfigFamily,
    ConfigFamilyResolution, ConfigLayer, ConfigRequirement, ConfigSource,
    capture_host_configuration, resolve_application_configuration,
    resolve_application_configuration_with_context,
};
pub use atomic_write::update_file;
pub use check::{
    ConfigCheck, ConfigProblem, ConfigProblemKind, check_config_files, check_config_text,
    cleared_prefix, load_config_text, quoted_key,
};

const STARTUP_SNAPSHOT_MARKER: &str = "_bmux_startup_snapshot";

fn startup_snapshot_error() -> ConfigError {
    ConfigError::ParseError {
        error: "invalid or unsupported private startup snapshot (source values redacted)"
            .to_owned(),
    }
}

// This is a representation selector, not an authorization or provenance claim.
// Exact matching prevents future versions from silently inheriting v1 behavior.
fn is_startup_snapshot(value: &bmux_toml::Value) -> Result<bool> {
    let Some(marker) = value.get(STARTUP_SNAPSHOT_MARKER) else {
        return Ok(false);
    };
    let Some(table) = marker.as_table() else {
        return Err(startup_snapshot_error());
    };
    if table.len() != 2
        || table.get("version").and_then(bmux_toml::Value::as_integer) != Some(1)
        || table
            .get("representation")
            .and_then(bmux_toml::Value::as_str)
            != Some("resolved-paths")
        || value.get("composition").is_some()
    {
        return Err(startup_snapshot_error());
    }
    Ok(true)
}

pub const RECORDINGS_DIR_OVERRIDE_ENV: &str = "BMUX_RECORDINGS_DIR";
pub const BMUX_CONFIG_ENV: &str = "BMUX_CONFIG";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigScopeTarget {
    pub name: String,
    pub attributes: BTreeMap<String, String>,
}

impl ConfigScopeTarget {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            attributes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_attribute(
        name: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self::new(name).attribute(key, value)
    }

    #[must_use]
    pub fn with_cwd(name: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self::new(name).cwd(cwd)
    }

    #[must_use]
    pub fn attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn cwd(self, cwd: impl Into<PathBuf>) -> Self {
        self.attribute("cwd", cwd.into().to_string_lossy().into_owned())
    }

    #[must_use]
    pub fn attribute_value(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).map(String::as_str)
    }

    #[must_use]
    pub fn cwd_path(&self) -> Option<PathBuf> {
        self.attribute_value("cwd").map(PathBuf::from)
    }

    #[must_use]
    pub fn global() -> Self {
        Self::new("global")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedConfigLoadRequest {
    pub target: ConfigScopeTarget,
    pub local_config_filename: String,
    /// Key paths a local (ancestor) document may not set, removed before it
    /// is merged; see [`strip_local_document_keys`]. The caller that consumes
    /// the result names what an untrusted project file must not control.
    pub local_denied_keys: Vec<Vec<String>>,
}

impl ScopedConfigLoadRequest {
    #[must_use]
    pub fn new(target: ConfigScopeTarget) -> Self {
        Self {
            target,
            local_config_filename: "bmux.toml".to_string(),
            local_denied_keys: Vec::new(),
        }
    }

    /// Remove these key paths from every local document before merging.
    #[must_use]
    pub fn with_local_denied_keys(mut self, keys: Vec<Vec<String>>) -> Self {
        self.local_denied_keys = keys;
        self
    }
}

/// Remove key paths from a local (ancestor) document.
///
/// Paths are removed both at its root and in
/// each `[bmux.scopes.<scope>.config]` overlay it declares. Each path is a
/// list of table keys (a key may itself contain dots); a `*` segment matches
/// every key at that depth. Missing keys and non-table values are ignored.
pub fn strip_local_document_keys(value: &mut bmux_toml::Value, denied: &[Vec<String>]) {
    fn strip(value: &mut bmux_toml::Value, path: &[String]) {
        let Some((head, rest)) = path.split_first() else {
            return;
        };
        let Some(table) = value.as_table_mut() else {
            return;
        };
        match (head.as_str(), rest.is_empty()) {
            ("*", true) => table.clear(),
            (_, true) => {
                table.remove(head);
            }
            ("*", false) => {
                for child in table.values_mut() {
                    strip(child, rest);
                }
            }
            (_, false) => {
                if let Some(child) = table.get_mut(head) {
                    strip(child, rest);
                }
            }
        }
    }
    for path in denied {
        strip(value, path);
        if let Some(scopes) = value
            .get_mut("bmux")
            .and_then(|bmux| bmux.get_mut("scopes"))
            .and_then(bmux_toml::Value::as_table_mut)
        {
            for scope in scopes.values_mut() {
                if let Some(config) = scope.get_mut("config") {
                    strip(config, path);
                }
            }
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ConfigLoadOverrides {
    /// Optional base layer merged BELOW the primary config (lowest precedence
    /// of all layers). Typically populated by the CLI bootstrap when a slot
    /// has `inherit_base = true` and points at `<config_dir>/base.toml`.
    pub base_config_path: Option<PathBuf>,
    /// Overlay from the `BMUX_CONFIG` env var. Merged between primary and CLI.
    pub env_config_path: Option<PathBuf>,
    /// Inline TOML environment overlay, above the environment file and below CLI.
    /// Contents are intentionally excluded from Debug output.
    pub env_config_toml: Option<String>,
    /// Overlay from the `--config` CLI flag. Highest precedence.
    pub cli_config_path: Option<PathBuf>,
}

impl std::fmt::Debug for ConfigLoadOverrides {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigLoadOverrides")
            .field("base_config_path", &self.base_config_path)
            .field("env_config_path", &self.env_config_path)
            .field(
                "env_config_toml",
                &self.env_config_toml.as_ref().map(|_| "<redacted>"),
            )
            .field("cli_config_path", &self.cli_config_path)
            .finish()
    }
}

impl ConfigLoadOverrides {
    #[must_use]
    pub fn from_env_with_cli(cli_config_path: Option<PathBuf>) -> Self {
        Self {
            base_config_path: None,
            env_config_path: switchy_env::var_os(BMUX_CONFIG_ENV).map(PathBuf::from),
            env_config_toml: switchy_env::var("BMUX_CONFIG_TOML").ok(),
            cli_config_path,
        }
    }

    /// Capture the overrides selected for this process, preserving startup
    /// precedence when a caller reloads through an explicitly resolved path.
    #[must_use]
    pub fn for_process() -> Self {
        process_config_overrides()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| Self::from_env_with_cli(None))
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.base_config_path.is_none()
            && self.env_config_path.is_none()
            && self.env_config_toml.is_none()
            && self.cli_config_path.is_none()
    }

    /// Fluent setter for [`Self::base_config_path`].
    #[must_use]
    pub fn with_base_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.base_config_path = path;
        self
    }
}

pub mod artifact_approval;
pub mod keybind;
pub mod live;
pub mod paths;
pub mod principal_id;
mod rendering;
pub mod web;

pub use bmux_config_doc::{ConfigDocSchema, FieldDoc};
pub use keybind::{KeyBindingConfig, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, ResolvedTimeout};
pub use paths::{ConfigPaths, ENV_OVERRIDE_DOCS, EnvOverrideDoc, SYSTEM_ENVIRONMENT};
pub use rendering::{
    RenderingBtermConfig, RenderingConfig, RenderingHtmlConfig, RenderingRaster3dConfig,
};

// simulation-safe: the command line's overrides, set at startup and never inside a run
type ProcessOverrides = std::sync::RwLock<Option<ConfigLoadOverrides>>;

fn process_config_overrides() -> &'static ProcessOverrides {
    // simulation-safe: the command line's overrides, set at startup and never inside a run
    static OVERRIDES: std::sync::OnceLock<ProcessOverrides> = std::sync::OnceLock::new();
    OVERRIDES.get_or_init(ProcessOverrides::default)
}

#[derive(Debug)]
pub struct ConfigOverrideGuard {
    previous: Option<ConfigLoadOverrides>,
}

impl Drop for ConfigOverrideGuard {
    fn drop(&mut self) {
        let mut guard = process_config_overrides()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (*guard).clone_from(&self.previous);
    }
}

/// Applies process-scoped config load overrides until the returned guard is dropped.
///
/// # Panics
///
/// Panics only if lock poisoning recovery fails unexpectedly.
#[must_use]
pub fn push_process_config_overrides(overrides: ConfigLoadOverrides) -> ConfigOverrideGuard {
    let mut guard = process_config_overrides()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = guard.clone();
    *guard = Some(overrides);
    drop(guard);
    ConfigOverrideGuard { previous }
}

/// Configuration error types
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Configuration file not found: {}", path.display())]
    FileNotFound { path: PathBuf },

    #[error("Failed to read configuration file: {error}")]
    ReadError { error: String },

    #[error("Failed to parse configuration: {error}")]
    ParseError { error: String },

    #[error("Invalid configuration value: {field} = {value}")]
    InvalidValue { field: String, value: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct CompositionConfig {
    active_profile: Option<String>,
    layer_order: Vec<String>,
    auto_select: Vec<CompositionAutoSelectRule>,
    profiles: BTreeMap<String, CompositionProfile>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct CompositionProfile {
    extends: Vec<String>,
    patch: bmux_toml::Table,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct CompositionAutoSelectRule {
    profile: String,
    cwd_prefix: Option<String>,
    host: Option<String>,
    os: Option<String>,
    term_prefix: Option<String>,
    runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompositionResolution {
    pub selected_profile: Option<String>,
    pub selected_profile_source: Option<String>,
    pub matched_auto_select_index: Option<usize>,
    pub layer_order: Vec<String>,
    pub available_profiles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompositionLayerChange {
    pub layer: String,
    pub changed_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompositionExplain {
    pub resolution: CompositionResolution,
    pub applied_layers: Vec<CompositionLayerChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopedConfigSource {
    pub path: PathBuf,
    pub applied: bool,
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopedConfigExplain {
    pub target_scope: String,
    pub cwd: Option<PathBuf>,
    pub global_config_path: PathBuf,
    pub local_config_filename: String,
    pub sources: Vec<ScopedConfigSource>,
    pub resolution: CompositionResolution,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ScopeListConfig {
    One(String),
    Many(Vec<String>),
}

impl ScopeListConfig {
    fn into_scopes(self) -> Vec<String> {
        match self {
            Self::One(scope) => vec![scope],
            Self::Many(scopes) => scopes,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct BmuxConfigMetadata {
    default_scope: Option<ScopeListConfig>,
}

fn normalize_scope_name(scope: &str) -> String {
    scope.trim().to_ascii_lowercase().replace('_', "-")
}

fn default_local_scopes() -> Vec<String> {
    vec!["pane".to_string(), "new-pane".to_string()]
}

fn parse_scope_selector(value: Option<ScopeListConfig>, fallback: Vec<String>) -> Vec<String> {
    value
        .map_or(fallback, ScopeListConfig::into_scopes)
        .into_iter()
        .map(|scope| normalize_scope_name(&scope))
        .filter(|scope| !scope.is_empty())
        .collect()
}

fn scope_matches(scopes: &[String], target: &ConfigScopeTarget) -> bool {
    let target_name = normalize_scope_name(&target.name);
    scopes
        .iter()
        .any(|scope| scope == "*" || scope == "all" || scope == &target_name)
}

fn remove_bmux_metadata(root: &mut bmux_toml::Table) -> Result<Option<BmuxConfigMetadata>> {
    let Some(bmux_value) = root.get_mut("bmux") else {
        return Ok(None);
    };
    let Some(bmux_table) = bmux_value.as_table_mut() else {
        return Err(ConfigError::ParseError {
            error: "[bmux] must be a table".to_string(),
        });
    };
    let metadata = bmux_table
        .remove("config")
        .map(|value| {
            bmux_toml::from_value::<BmuxConfigMetadata>(value).map_err(|error| {
                ConfigError::ParseError {
                    error: format!("invalid [bmux.config] metadata: {error}"),
                }
            })
        })
        .transpose()?;
    if bmux_table.is_empty() {
        root.remove("bmux");
    }
    Ok(metadata)
}

fn scoped_overlay_for_target(
    root: &mut bmux_toml::Table,
    target: &ConfigScopeTarget,
) -> Result<Option<bmux_toml::Value>> {
    let Some(bmux_value) = root.get_mut("bmux") else {
        return Ok(None);
    };
    let Some(bmux_table) = bmux_value.as_table_mut() else {
        return Err(ConfigError::ParseError {
            error: "[bmux] must be a table".to_string(),
        });
    };
    let Some(scopes_value) = bmux_table.get_mut("scopes") else {
        if bmux_table.is_empty() {
            root.remove("bmux");
        }
        return Ok(None);
    };
    let Some(scopes_table) = scopes_value.as_table_mut() else {
        return Err(ConfigError::ParseError {
            error: "[bmux.scopes] must be a table".to_string(),
        });
    };

    let target_scope = normalize_scope_name(&target.name);
    let mut merged = bmux_toml::Value::Table(bmux_toml::Table::new());
    let mut loaded_any = false;
    for (scope_key, scope_value) in scopes_table.iter_mut() {
        let overlay_scope = normalize_scope_name(scope_key);
        if overlay_scope != target_scope && overlay_scope != "all" {
            continue;
        }
        let Some(config_block) = scope_value.as_table_mut() else {
            return Err(ConfigError::ParseError {
                error: format!("[bmux.scopes.{scope_key}] must be a table"),
            });
        };
        let Some(config_value) = config_block.get("config") else {
            continue;
        };
        merge_toml_value(&mut merged, config_value.clone());
        loaded_any = true;
    }

    bmux_table.remove("scopes");
    if bmux_table.is_empty() {
        root.remove("bmux");
    }
    Ok(loaded_any.then_some(merged))
}

fn scoped_local_overlay_for_target(
    value: bmux_toml::Value,
    target: &ConfigScopeTarget,
) -> Result<Option<bmux_toml::Value>> {
    let (overlay, _scopes) = scoped_local_overlay_for_target_with_scopes(value, target)?;
    Ok(overlay)
}

fn scoped_local_overlay_for_target_with_scopes(
    mut value: bmux_toml::Value,
    target: &ConfigScopeTarget,
) -> Result<(Option<bmux_toml::Value>, Vec<String>)> {
    let Some(root) = value.as_table_mut() else {
        return Err(ConfigError::ParseError {
            error: "config root must be a table".to_string(),
        });
    };

    let scoped_overlay = scoped_overlay_for_target(root, target)?;
    let metadata = remove_bmux_metadata(root)?;
    let default_scopes = parse_scope_selector(
        metadata.and_then(|metadata| metadata.default_scope),
        default_local_scopes(),
    );
    let mut matched_scopes = Vec::new();

    let mut merged = bmux_toml::Value::Table(bmux_toml::Table::new());
    let mut loaded_any = scope_matches(&default_scopes, target) && !root.is_empty();
    if loaded_any {
        matched_scopes.extend(default_scopes);
        merge_toml_value(&mut merged, value);
    }
    if let Some(scoped_overlay) = scoped_overlay {
        matched_scopes.push(normalize_scope_name(&target.name));
        merge_toml_value(&mut merged, scoped_overlay);
        loaded_any = true;
    }
    Ok((loaded_any.then_some(merged), matched_scopes))
}

fn built_in_composition_profiles() -> BTreeMap<String, CompositionProfile> {
    fn parse_builtin_patch(profile_id: &str, source: &str) -> bmux_toml::Table {
        match bmux_toml::from_str::<bmux_toml::Table>(source) {
            Ok(table) => table,
            Err(error) => {
                panic!("invalid built-in composition profile '{profile_id}': {error}")
            }
        }
    }

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "vim".to_string(),
        CompositionProfile {
            extends: vec![],
            patch: parse_builtin_patch("vim", include_str!("../profiles/vim.toml")),
        },
    );

    profiles.insert(
        "tmux_compat".to_string(),
        CompositionProfile {
            extends: vec![],
            patch: parse_builtin_patch("tmux_compat", include_str!("../profiles/tmux_compat.toml")),
        },
    );

    profiles.insert(
        "zellij_compat".to_string(),
        CompositionProfile {
            extends: vec![],
            patch: parse_builtin_patch(
                "zellij_compat",
                include_str!("../profiles/zellij_compat.toml"),
            ),
        },
    );

    profiles
}

fn canonical_profile_id(profile_id: &str) -> String {
    profile_id.trim().to_ascii_lowercase()
}

fn evaluate_auto_select_rule(
    rule: &CompositionAutoSelectRule,
    context: &ConfigEvaluationContext,
) -> bool {
    if let Some(cwd_prefix) = &rule.cwd_prefix {
        let Some(cwd) = &context.cwd else {
            return false;
        };
        let cwd_value = cwd.to_string_lossy().to_string();
        if !cwd_value.starts_with(cwd_prefix) {
            return false;
        }
    }
    if let Some(host) = &rule.host {
        let candidate = context
            .variable("HOSTNAME")
            .or_else(|| context.variable("HOST"))
            .unwrap_or_default();
        if !candidate.eq_ignore_ascii_case(host) {
            return false;
        }
    }
    if let Some(os) = &rule.os
        && !std::env::consts::OS.eq_ignore_ascii_case(os)
    {
        return false;
    }
    if let Some(term_prefix) = &rule.term_prefix {
        let term = context.variable("TERM").unwrap_or_default();
        if !term
            .to_ascii_lowercase()
            .starts_with(&term_prefix.to_ascii_lowercase())
        {
            return false;
        }
    }
    if let Some(runtime_name) = &rule.runtime {
        let runtime = context.variable("BMUX_RUNTIME").unwrap_or_default();
        if !runtime.eq_ignore_ascii_case(runtime_name) {
            return false;
        }
    }
    true
}

fn merge_toml_value(base: &mut bmux_toml::Value, overlay: bmux_toml::Value) {
    engine::merge(base, overlay);
}

fn collect_changed_paths(
    before: Option<&bmux_toml::Value>,
    after: Option<&bmux_toml::Value>,
    prefix: &str,
    out: &mut std::collections::BTreeSet<String>,
) {
    match (before, after) {
        (None, None) => {}
        (Some(left), Some(right)) if left == right => {}
        (Some(bmux_toml::Value::Table(left)), Some(bmux_toml::Value::Table(right))) => {
            let keys = left
                .keys()
                .chain(right.keys())
                .cloned()
                .collect::<std::collections::BTreeSet<_>>();
            for key in keys {
                let next_prefix = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_changed_paths(left.get(&key), right.get(&key), &next_prefix, out);
            }
        }
        _ => {
            if prefix.is_empty() {
                out.insert("<root>".to_string());
            } else {
                out.insert(prefix.to_string());
            }
        }
    }
}

fn changed_paths(before: &bmux_toml::Value, after: &bmux_toml::Value) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    collect_changed_paths(Some(before), Some(after), "", &mut out);
    out.into_iter().collect()
}

fn resolve_config_override_path(value: &std::ffi::OsStr) -> PathBuf {
    let path = PathBuf::from(value);
    if switchy_fs::is_absolute(&path) {
        return path;
    }
    switchy_env::current_dir().map_or_else(|_| path.clone(), |cwd| cwd.join(path.clone()))
}

fn reject_removed_presentation_settings(value: &bmux_toml::Value, path: &str) -> Result<()> {
    let prefix: Vec<_> = path
        .split('.')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    removed_presentation_setting(value, &prefix).map_or(Ok(()), |(path, message)| {
        Err(ConfigError::InvalidValue {
            field: path.join("."),
            value: message.to_owned(),
        })
    })
}

/// The first setting in `value`, which is at `path`, that bmux had once, and what is there
/// instead.
fn removed_presentation_setting(
    value: &bmux_toml::Value,
    path: &[String],
) -> Option<(Vec<String>, &'static str)> {
    for (key, child) in value.as_table()? {
        let mut child_path = path.to_vec();
        child_path.push(key.clone());
        if key == "status_bar" && path.is_empty() {
            return Some((
                child_path,
                "removed; configure plugins.settings.\"bmux.tab_bar\" or plugins.settings.\"bmux.sidebar\" instead",
            ));
        }
        if key == "status_position" && path.last().is_some_and(|table| table == "appearance") {
            return Some((
                child_path,
                "removed; configure plugins.settings.\"bmux.tab_bar\".placement instead",
            ));
        }
        if let Some(found) = removed_presentation_setting(child, &child_path) {
            return Some(found);
        }
    }
    None
}

fn load_toml_file(path: &std::path::Path) -> Result<bmux_toml::Value> {
    // Anchor relative paths exactly as legacy capture does; never lexically
    // normalize parent components across a symlink.
    let path = crate::resolve_config_override_path(path.as_os_str());
    let value = engine::capture(&path)?.ok_or_else(|| ConfigError::ReadError {
        error: format!("configuration file not found ({})", path.display()),
    })?;
    reject_removed_presentation_settings(&value, "")?;
    Ok(value)
}

/// The file at `path`, which may be missing.
fn file_layer(path: &std::path::Path) -> bmux_config_composition::Layer {
    bmux_config_composition::Layer::File {
        path: resolve_config_override_path(path.as_os_str()),
        requirement: bmux_config_composition::Requirement::Optional,
    }
}

/// The name of the layer that is the main configuration file.
const PRIMARY_LAYER: &str = "primary";

/// The layers around the main one, `primary`, lowest precedence first: base file (unless
/// `BMUX_NO_BASE_CONFIG` drops it), primary, mutable state overlay, `BMUX_CONFIG`,
/// `BMUX_CONFIG_TOML`, `--config`. Only the files a user named must exist.
fn layers_with(
    primary: bmux_config_composition::Layer,
    state: &std::path::Path,
    overrides: &ConfigLoadOverrides,
) -> Vec<(String, bmux_config_composition::Layer)> {
    use bmux_config_composition::{Layer, Requirement};
    let required = |path: &std::ffi::OsStr| Layer::File {
        path: resolve_config_override_path(path),
        requirement: Requirement::Required,
    };
    let mut layers = Vec::new();
    if let Some(base) = &overrides.base_config_path
        && !base_config_disabled()
    {
        layers.push(("base".to_owned(), file_layer(base)));
    }
    layers.push((PRIMARY_LAYER.to_owned(), primary));
    layers.push(("state".to_owned(), file_layer(state)));
    if let Some(path) = &overrides.env_config_path {
        layers.push((BMUX_CONFIG_ENV.to_owned(), required(path.as_os_str())));
    }
    if let Some(text) = &overrides.env_config_toml {
        layers.push(("BMUX_CONFIG_TOML".to_owned(), Layer::Text(text.clone())));
    }
    if let Some(path) = &overrides.cli_config_path {
        layers.push(("--config".to_owned(), required(path.as_os_str())));
    }
    layers
}

fn merged_raw_config_value_with_overrides(
    base_path: &std::path::Path,
    explicit_overrides: Option<&ConfigLoadOverrides>,
) -> Result<Option<bmux_toml::Value>> {
    merged_raw_config_value_with_primary(base_path, file_layer(base_path), explicit_overrides)
}

/// The layers that the configuration at `base_path` is loaded from, with `primary` as what that
/// file holds. Loading, checking and following a configuration all take them from here.
fn config_layers(
    base_path: &std::path::Path,
    primary: bmux_config_composition::Layer,
    explicit_overrides: Option<&ConfigLoadOverrides>,
) -> Vec<(String, bmux_config_composition::Layer)> {
    // Apply override layers (base / env / cli) only when:
    //   - the caller provided explicit non-empty overrides, OR
    //   - the base_path points at the current default config file.
    //
    // Process-scoped overrides belong to default-config loading. Applying them
    // to unrelated explicit paths makes independent loads interfere and can
    // redirect a caller to another task's temporary file.
    let explicit = explicit_overrides
        .filter(|overrides| !overrides.is_empty())
        .cloned();
    let default = ConfigPaths::default();
    let overrides = match explicit {
        Some(overrides) => overrides,
        None if base_path == default.config_file() => ConfigLoadOverrides::for_process(),
        None => return vec![(PRIMARY_LAYER.to_owned(), primary)],
    };
    layers_with(primary, &default.state_config_file(), &overrides)
}

/// The composed layers of the configuration at `base_path`, with `primary` as what that file
/// holds.
fn merged_raw_config_value_with_primary(
    base_path: &std::path::Path,
    primary: bmux_config_composition::Layer,
    explicit_overrides: Option<&ConfigLoadOverrides>,
) -> Result<Option<bmux_toml::Value>> {
    use bmux_config_composition::{Layer, Requirement};
    let mut layers = Vec::new();
    for (name, layer) in config_layers(base_path, primary, explicit_overrides) {
        if let Layer::File { path, requirement } = &layer
            && !switchy_fs::exists(path)
        {
            if *requirement == Requirement::Required {
                return Err(ConfigError::FileNotFound { path: path.clone() });
            }
            continue;
        }
        layers.push((name, layer));
    }
    let merged = engine::compose(layers)?;
    if let Some(value) = &merged {
        reject_removed_presentation_settings(value, "")?;
    }
    Ok(merged)
}

fn merged_raw_config_value_for_scope(
    base_path: &std::path::Path,
    explicit_overrides: Option<&ConfigLoadOverrides>,
    request: &ScopedConfigLoadRequest,
) -> Result<Option<bmux_toml::Value>> {
    let mut merged = merged_raw_config_value_with_overrides(base_path, explicit_overrides)?
        .unwrap_or_else(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
    let mut loaded_any = !matches!(&merged, bmux_toml::Value::Table(table) if table.is_empty());

    if let Some(cwd) = request.target.cwd_path() {
        for document in
            ConfigFamily::capture_ancestors(&cwd, &request.local_config_filename, base_path)?
                .documents
        {
            let Some(mut local_value) = document.value else {
                continue;
            };
            strip_local_document_keys(&mut local_value, &request.local_denied_keys);
            if let Some(overlay) = scoped_local_overlay_for_target(local_value, &request.target)? {
                merge_toml_value(&mut merged, overlay);
                loaded_any = true;
            }
        }
    }

    Ok(loaded_any.then_some(merged))
}

fn base_config_disabled() -> bool {
    switchy_env::var(bmux_slots::NO_BASE_CONFIG_ENV).is_ok_and(|v| {
        let t = v.trim().to_ascii_lowercase();
        matches!(t.as_str(), "1" | "true" | "yes" | "on")
    })
}

fn apply_forced_profile(
    raw_value: &mut bmux_toml::Value,
    forced_profile: Option<&str>,
) -> std::result::Result<(), ConfigError> {
    if let Some(profile_id) = forced_profile
        && let Some(root) = raw_value.as_table_mut()
    {
        let composition_value = root
            .entry("composition".to_string())
            .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
        let composition_table =
            composition_value
                .as_table_mut()
                .ok_or_else(|| ConfigError::ParseError {
                    error: "[composition] must be a table".to_string(),
                })?;
        composition_table.insert(
            "active_profile".to_string(),
            bmux_toml::Value::String(profile_id.to_string()),
        );
    }
    Ok(())
}

fn parse_composition_config(
    root: &bmux_toml::Table,
) -> std::result::Result<CompositionConfig, ConfigError> {
    let Some(value) = root.get("composition") else {
        return Ok(CompositionConfig::default());
    };
    let parsed: CompositionConfig =
        bmux_toml::from_value(value.clone()).map_err(|error| ConfigError::ParseError {
            error: format!("invalid [composition] config: {error}"),
        })?;
    Ok(parsed)
}

#[cfg(test)]
fn resolve_profile_patch(
    requested_profile_id: &str,
    profiles: &BTreeMap<String, CompositionProfile>,
) -> std::result::Result<bmux_toml::Table, ConfigError> {
    engine::profile(requested_profile_id, profiles)
}

#[allow(clippy::too_many_lines)]
// Composition resolution intentionally keeps validation and merge flow in one place
// so precedence behavior is easy to audit end-to-end.
fn resolve_composed_config_value(
    raw: &bmux_toml::Value,
) -> std::result::Result<(bmux_toml::Value, CompositionResolution), ConfigError> {
    let (resolved, resolution, _applied_layers) = resolve_composed_config_value_with_explain(raw)?;
    Ok((resolved, resolution))
}

fn resolve_composed_config_value_with_explain(
    raw: &bmux_toml::Value,
) -> std::result::Result<
    (
        bmux_toml::Value,
        CompositionResolution,
        Vec<CompositionLayerChange>,
    ),
    ConfigError,
> {
    resolve_composed_config_value_with_initial(
        raw,
        bmux_toml::to_value(&BmuxConfig::default()).map_err(|error| ConfigError::ParseError {
            error: format!("failed to serialize default config: {error}"),
        })?,
    )
}

// Both standalone loading and explicit application families use this resolver.
// Supplying an empty table keeps a family sparse until cross-family precedence
// has been applied; supplying defaults preserves standalone BMUX behavior.
fn resolve_composed_config_value_with_initial(
    raw: &bmux_toml::Value,
    resolved: bmux_toml::Value,
) -> Result<(
    bmux_toml::Value,
    CompositionResolution,
    Vec<CompositionLayerChange>,
)> {
    resolve_composed_config_value_with_context(raw, resolved, &ConfigEvaluationContext::capture())
}

fn resolve_composed_config_value_with_context(
    raw: &bmux_toml::Value,
    resolved: bmux_toml::Value,
    context: &ConfigEvaluationContext,
) -> Result<(
    bmux_toml::Value,
    CompositionResolution,
    Vec<CompositionLayerChange>,
)> {
    use bmux_config_composition::{Document, SourceId, TomlCodec};
    let raw = Document::new(
        TomlCodec::from_toml(raw.clone()).map_err(document_composition::error)?,
        SourceId(0),
    );
    let initial = Document::new(
        TomlCodec::from_toml(resolved).map_err(document_composition::error)?,
        SourceId(0),
    );
    let (resolved, resolution, layers) =
        resolve_composed_document_with_context(raw, initial, context, None)?;
    Ok((
        TomlCodec::to_toml(&resolved.value).map_err(document_composition::error)?,
        resolution,
        layers,
    ))
}

// Keep product layer selection together; all value/provenance composition uses the engine.
#[allow(clippy::too_many_lines)]
fn resolve_composed_document_with_context(
    mut raw_document: bmux_config_composition::Document,
    mut resolved: bmux_config_composition::Document,
    context: &ConfigEvaluationContext,
    forced_profile: Option<&str>,
) -> Result<(
    bmux_config_composition::Document,
    CompositionResolution,
    Vec<CompositionLayerChange>,
)> {
    use bmux_config_composition::TomlCodec;
    let raw = TomlCodec::to_toml(&raw_document.value).map_err(document_composition::error)?;
    is_startup_snapshot(&raw)?;
    let mut raw_table = raw
        .as_table()
        .cloned()
        .ok_or_else(|| ConfigError::ParseError {
            error: "config root must be a table".to_string(),
        })?;
    let mut composition = parse_composition_config(&raw_table)?;
    if let Some(profile) = forced_profile {
        composition.active_profile = Some(profile.to_owned());
    }
    raw_table.remove("composition");
    let profiles = document_composition::profiles(&raw_document)?;
    raw_document.remove_key("composition");

    let auto_selected_profile = composition
        .auto_select
        .iter()
        .position(|rule| evaluate_auto_select_rule(rule, context))
        .map(|index| {
            (
                index,
                canonical_profile_id(&composition.auto_select[index].profile),
            )
        });
    let active_profile = composition
        .active_profile
        .as_deref()
        .map(canonical_profile_id)
        .or_else(|| {
            auto_selected_profile
                .as_ref()
                .map(|(_, profile)| profile.clone())
        });

    let default_layers = if active_profile.is_some() {
        vec![
            "defaults".to_string(),
            "profile:active".to_string(),
            "config".to_string(),
        ]
    } else {
        vec!["defaults".to_string(), "config".to_string()]
    };
    let layer_order = if composition.layer_order.is_empty() {
        default_layers
    } else {
        composition.layer_order
    };

    let mut applied_layers = Vec::new();

    for layer in &layer_order {
        let before = TomlCodec::to_toml(&resolved.value).map_err(document_composition::error)?;
        match layer.as_str() {
            "defaults" => {}
            "config" => {
                rebound::merge(&mut resolved, raw_document.clone())
                    .map_err(document_composition::error)?;
            }
            "profile:active" => {
                let Some(active_profile) = active_profile.as_deref() else {
                    return Err(ConfigError::InvalidValue {
                        field: "composition.layer_order".to_string(),
                        value: "layer 'profile:active' requires composition.active_profile"
                            .to_string(),
                    });
                };
                let patch = document_composition::profile(active_profile, &profiles)?;
                rebound::merge(&mut resolved, patch).map_err(document_composition::error)?;
            }
            _ if layer.starts_with("profile:") => {
                let profile_id = layer.trim_start_matches("profile:");
                let patch = document_composition::profile(profile_id, &profiles)?;
                rebound::merge(&mut resolved, patch).map_err(document_composition::error)?;
            }
            unknown => {
                return Err(ConfigError::InvalidValue {
                    field: "composition.layer_order".to_string(),
                    value: format!("unknown layer '{unknown}'"),
                });
            }
        }

        applied_layers.push(CompositionLayerChange {
            layer: layer.clone(),
            changed_paths: changed_paths(
                &before,
                &TomlCodec::to_toml(&resolved.value).map_err(document_composition::error)?,
            ),
        });
    }

    let mut available_profiles = profiles.keys().cloned().collect::<Vec<_>>();
    available_profiles.sort();
    let resolution = CompositionResolution {
        selected_profile: active_profile,
        selected_profile_source: if composition.active_profile.is_some() {
            Some("composition.active_profile".to_string())
        } else if auto_selected_profile.is_some() {
            Some("composition.auto_select".to_string())
        } else {
            None
        },
        matched_auto_select_index: auto_selected_profile.map(|(index, _)| index),
        layer_order,
        available_profiles,
    };

    Ok((resolved, resolution, applied_layers))
}

/// Root configuration structure for bmux, deserialized from `bmux.toml`
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(reload = "restart")]
#[serde(default)]
pub struct BmuxConfig {
    /// Core session defaults: shell, scrollback depth, and server connection settings
    #[config_doc(nested)]
    pub general: GeneralConfig,
    /// Local browser presentation listener and access policy
    #[config_doc(nested)]
    pub web: WebConfig,
    /// Presenter plugin browser output defaults (disabled unless explicitly selected)
    #[config_doc(nested)]
    #[serde(skip_serializing_if = "PresenterConfig::is_default")]
    pub presenter: PresenterConfig,
    /// Visual styling: pane borders and window titles
    #[config_doc(nested)]
    pub appearance: AppearanceConfig,
    /// Runtime behavior toggles for terminal protocol handling, layout persistence, and build compatibility
    #[config_doc(nested)]
    pub behavior: BehaviorConfig,
    /// Settings for multiple clients attached to the same session
    #[config_doc(nested)]
    pub multi_client: MultiClientConfig,
    /// Keyboard shortcuts organized by scope and interaction mode
    #[config_doc(nested)]
    pub keybindings: KeyBindingConfig,
    /// Plugin discovery, enablement, and per-plugin settings
    #[config_doc(nested)]
    pub plugins: PluginConfig,
    /// Local and remote connection target profiles
    #[config_doc(nested)]
    pub connections: ConnectionsConfig,
    /// Clipboard integration and remote sync behavior
    #[config_doc(nested)]
    pub clipboard: ClipboardConfig,
    /// Session recording for terminal replay, debugging, and playbook generation
    #[config_doc(nested)]
    pub recording: RecordingConfig,
    /// Performance diagnostics capture controls and telemetry safety limits
    #[config_doc(nested)]
    pub performance: PerformanceConfig,
    /// Which GPU, CPU threads and SIMD level renderers use
    #[config_doc(nested)]
    pub rendering: RenderingConfig,
    /// Runtime diagnostic log rotation, retention, and sink selection
    #[config_doc(nested)]
    pub logs: LogsConfig,
    /// Structured operational diagnostics captured from tracing events
    #[config_doc(nested)]
    pub diagnostics: DiagnosticsConfig,
    /// Kiosk profiles and SSH/bootstrap settings for locked-down access flows
    #[config_doc(nested)]
    pub kiosk: KioskConfig,
    /// Sandbox workflow defaults for cleanup and isolation operations
    #[config_doc(nested)]
    pub sandbox: SandboxConfig,
    /// What `bmux` without a command does, and how its start screen looks
    #[config_doc(nested)]
    pub start: StartConfig,
}

/// What `bmux` without a command does, and how its start screen looks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "start", reload = "restart")]
#[serde(default)]
pub struct StartConfig {
    /// What a start does. Unset, it is what "Always do this" was ticked for on the start screen,
    /// which is shown until then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_launch: Option<OnLaunch>,
    /// The start screen's scene: `living-light`, `deep-space`, `retro-glass`, or `random` for
    /// another each time. Unset, it is the one it was left in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scene: Option<String>,
    /// How much moves on the start screen. Unset, the sky stands still over SSH.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motion: Option<StartMotion>,
}

/// What a start does.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum OnLaunch {
    /// Show the start screen.
    #[default]
    Ask,
    /// Go on in the session used last: one that runs, else a saved one.
    Continue,
    /// Bring back the session saved last.
    Saved,
    /// Start a new session.
    Fresh,
}

/// How much moves on the start screen.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum StartMotion {
    #[default]
    Full,
    /// Only what somebody moves.
    Calm,
    Off,
}

/// Declarative defaults consumed by the presenter plugin, not core runtime behavior.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "presenter", reload = "restart")]
#[serde(default)]
pub struct PresenterConfig {
    /// Browser output configuration
    #[config_doc(nested)]
    pub web: PresenterWebConfig,
}

impl PresenterConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Browser output configuration for the presenter plugin.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "presenter.web", reload = "restart")]
#[serde(default)]
pub struct PresenterWebConfig {
    /// Browser output mode: off, mirror terminal output, or browser only
    pub mode: PresenterWebMode,
    /// Advanced asset directory override; absent assets are prepared lazily when enabled
    pub assets: Option<std::path::PathBuf>,
}

/// Explicit presenter browser output mode; configured assets never implicitly enable output.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PresenterWebMode {
    /// Terminal output only
    #[default]
    Off,
    /// Terminal and browser output
    Mirror,
    /// Browser output only
    Only,
}

/// Browser hosting with opt-in token authentication.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "web", reload = "restart")]
#[serde(default, from = "WebConfigFile", into = "WebConfigFile")]
pub struct WebConfig {
    /// Listener IP (default 127.0.0.1); independent of authentication
    pub host: std::net::IpAddr,
    /// Optional URL-display IP hint; does not restrict request hosts
    pub public_host: Option<std::net::IpAddr>,
    /// Optional exact HTTP Host authorities including port; empty accepts any valid host
    pub allowed_hosts: Vec<String>,
    /// HTTP port; zero requests an ephemeral port
    pub port: u16,
    /// Browser authentication: none (local users) or token (capability URL)
    pub auth: WebAuth,
    /// Whether the configuration file named `auth` (rather than leaving the
    /// default): an unset mode switches to token beyond loopback, a named one
    /// is kept. An unset mode is not serialized, so the defaults the loader
    /// merges under a file never make it look set.
    auth_configured: bool,
}
impl Default for WebConfig {
    fn default() -> Self {
        Self {
            host: std::net::Ipv4Addr::LOCALHOST.into(),
            public_host: None,
            allowed_hosts: Vec::new(),
            port: 8080,
            auth: WebAuth::None,
            auth_configured: false,
        }
    }
}
impl WebConfig {
    /// Whether the configuration named `auth` explicitly.
    #[must_use]
    pub const fn auth_configured(&self) -> bool {
        self.auth_configured
    }

    /// This configuration with `auth` named explicitly (as a file setting it).
    #[must_use]
    pub const fn with_configured_auth(mut self, auth: WebAuth) -> Self {
        self.auth = auth;
        self.auth_configured = true;
        self
    }
}

/// `[web]` as written in a file: an absent `auth` stays distinguishable from
/// one set to the default.
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct WebConfigFile {
    host: std::net::IpAddr,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_host: Option<std::net::IpAddr>,
    allowed_hosts: Vec<String>,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth: Option<WebAuth>,
}
impl Default for WebConfigFile {
    fn default() -> Self {
        let defaults = WebConfig::default();
        Self {
            host: defaults.host,
            public_host: defaults.public_host,
            allowed_hosts: defaults.allowed_hosts,
            port: defaults.port,
            auth: None,
        }
    }
}
impl From<WebConfig> for WebConfigFile {
    fn from(config: WebConfig) -> Self {
        Self {
            host: config.host,
            public_host: config.public_host,
            allowed_hosts: config.allowed_hosts,
            port: config.port,
            auth: config.auth_configured.then_some(config.auth),
        }
    }
}
impl From<WebConfigFile> for WebConfig {
    fn from(file: WebConfigFile) -> Self {
        Self {
            host: file.host,
            public_host: file.public_host,
            allowed_hosts: file.allowed_hosts,
            port: file.port,
            auth: file.auth.unwrap_or_default(),
            auth_configured: file.auth.is_some(),
        }
    }
}
/// Authentication for the browser listener.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum WebAuth {
    #[default]
    None,
    Token,
}

/// Clipboard integration and remote sync behavior.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "clipboard", reload = "live")]
#[serde(default)]
pub struct ClipboardConfig {
    /// Remote clipboard sync policy.
    #[config_doc(nested)]
    pub remote_sync: ClipboardRemoteSyncConfig,
    /// What a program in a pane may do to the clipboard by writing OSC 52: `ask` (the first
    /// write from a pane asks; the answer holds for that pane while attached), `allow`, or `deny`.
    pub osc52: ClipboardOsc52Policy,
    /// When an attach copies through the terminal it runs in (OSC 52) instead of this machine's
    /// clipboard: `auto` (inside an SSH session, and when this machine has no clipboard),
    /// `always`, or `never`. With `BMUX_CLIPBOARD_BACKEND=command` in the attach's environment,
    /// `auto` uses this machine's clipboard command first, also inside SSH, and the terminal only
    /// when that fails. The terminal has to allow it; tmux needs `set-clipboard on`.
    pub copy_to_terminal: ClipboardCopyToTerminal,
}

/// Whether programs in panes may set the clipboard (OSC 52).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardOsc52Policy {
    /// Ask on a pane's first write; the answer holds for that pane while attached.
    #[default]
    Ask,
    /// Write without asking.
    Allow,
    /// Never write.
    Deny,
}

/// When an attach copies through the terminal it runs in.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardCopyToTerminal {
    /// Inside an SSH session, unless `BMUX_CLIPBOARD_BACKEND=command` chooses a clipboard
    /// command, and when copying on this machine fails.
    #[default]
    Auto,
    /// Every copy.
    Always,
    /// No copy.
    Never,
}

/// Handing this machine's clipboard to the server it is attached to, so that programs in panes
/// can paste it.
///
/// Only a server on this machine that uses another clipboard, such as that of another login or
/// display, is given it, and only by an attach that may type. What a password manager marked as
/// secret is never handed over. On Windows, which cannot tell a server on another machine, nothing
/// is. See `docs/clipboard-sync.md`.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(reload = "live")]
#[serde(default)]
pub struct ClipboardRemoteSyncConfig {
    /// Hand over the clipboard, on attaching, on focus and on the first input after a pause.
    pub enabled: bool,
    /// Sync trigger mode.
    pub mode: ClipboardRemoteSyncMode,
    /// Sync text clipboard payloads.
    pub text: bool,
    /// Sync PNG/image clipboard payloads.
    pub images: bool,
    /// Maximum text clipboard bytes to sync.
    pub max_text_bytes: u64,
    /// Maximum image clipboard bytes to sync.
    pub max_image_bytes: u64,
    /// Maximum total clipboard payload bytes to sync.
    pub max_total_bytes: u64,
    /// Minimum milliseconds between sync attempts per client process.
    pub min_interval_ms: u64,
    /// Debounce milliseconds for focus/activity-triggered syncs.
    pub debounce_ms: u64,
    /// Idle milliseconds before first-input fallback triggers sync.
    pub idle_after_ms: u64,
    /// Clipboard request timeout in milliseconds.
    pub request_timeout_ms: u64,
}

impl Default for ClipboardRemoteSyncConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: ClipboardRemoteSyncMode::FocusLazy,
            text: true,
            images: true,
            max_text_bytes: 1024 * 1024,
            max_image_bytes: 10 * 1024 * 1024,
            max_total_bytes: 10 * 1024 * 1024,
            min_interval_ms: 1_000,
            debounce_ms: 250,
            idle_after_ms: 2_000,
            request_timeout_ms: 500,
        }
    }
}

/// Remote clipboard sync trigger mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardRemoteSyncMode {
    Off,
    Manual,
    #[default]
    FocusLazy,
    PasteLazy,
    Eager,
}

/// Structured operational diagnostics captured from tracing events.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "diagnostics", reload = "restart")]
#[serde(default)]
pub struct DiagnosticsConfig {
    /// Enable the operational diagnostics event sink.
    pub enabled: bool,
    /// Persist selected diagnostics to `$BMUX_STATE_DIR/diagnostics/events.jsonl`,
    /// then `events.1.jsonl` and so on. The newest two files are kept, of 16 MiB each.
    pub persist: bool,
    /// Minimum event level captured when no component override applies.
    pub min_level: DiagnosticTraceLevel,
    /// Component-specific capture policy keyed by semantic component name.
    #[config_doc(nested, map_key = "<component>")]
    pub components: BTreeMap<String, DiagnosticsComponentConfig>,
    /// Target/module-prefix rules for automatically assigning semantic components.
    #[config_doc(nested, map_key = "<target-prefix>")]
    pub targets: BTreeMap<String, DiagnosticsTargetConfig>,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            persist: true,
            min_level: DiagnosticTraceLevel::Warn,
            components: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDoc)]
#[serde(default)]
pub struct DiagnosticsComponentConfig {
    /// Minimum event level captured for this component.
    pub min_level: Option<DiagnosticTraceLevel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDoc)]
#[serde(default)]
pub struct DiagnosticsTargetConfig {
    /// Semantic component name assigned to matching tracing targets.
    pub component: String,
    /// Optional minimum event level captured for this target rule.
    pub min_level: Option<DiagnosticTraceLevel>,
}

/// Tracing level used by operational diagnostics capture policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticTraceLevel {
    Error,
    #[default]
    Warn,
    Info,
    Debug,
    Trace,
}

/// Kiosk profile configuration for SSH-first locked sessions.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "kiosk", reload = "live")]
#[serde(default)]
pub struct KioskConfig {
    /// Shared defaults inherited by all kiosk profiles.
    #[config_doc(nested)]
    pub defaults: KioskDefaultsConfig,
    /// Named kiosk profile overrides.
    #[config_doc(nested, map_key = "<name>")]
    pub profiles: BTreeMap<String, KioskProfileConfig>,
    /// Optional file output locations used by `bmux kiosk init`.
    #[config_doc(nested)]
    pub files: KioskFilesConfig,
}

/// Shared kiosk defaults.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(reload = "live")]
#[serde(default, from = "KioskDefaultsFile", into = "KioskDefaultsFile")]
pub struct KioskDefaultsConfig {
    /// Enable kiosk features and commands. Only an explicit `false` refuses
    /// kiosk attach; leaving it unset allows it (tokens are still required).
    pub enabled: bool,
    /// Default SSH user when profiles do not override it.
    pub ssh_user: String,
    /// Default role assigned to issued kiosk tokens.
    pub role: KioskRole,
    /// Allow detach in kiosk attach mode.
    pub allow_detach: bool,
    /// Default issued token TTL in seconds.
    pub token_ttl_secs: u64,
    /// Require one-time token usage by default.
    pub one_shot: bool,
    /// Sandbox mode preference.
    pub sandbox: KioskSandboxMode,
    /// Whether the configuration named `enabled` (rather than leaving the
    /// default). An unset value is not serialized, so the defaults the loader
    /// merges under a file never make it look set. (`Some` marks it named;
    /// `enabled` holds the value.)
    enabled_named: Option<()>,
}

impl Default for KioskDefaultsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ssh_user: "bmux-kiosk".to_string(),
            role: KioskRole::Observer,
            allow_detach: false,
            token_ttl_secs: 15 * 60,
            one_shot: true,
            sandbox: KioskSandboxMode::Auto,
            enabled_named: None,
        }
    }
}

impl KioskDefaultsConfig {
    /// `enabled` as configured: `None` when the configuration left it unset.
    #[must_use]
    pub fn enabled_setting(&self) -> Option<bool> {
        self.enabled_named.map(|()| self.enabled)
    }

    /// Whether kiosk attach is allowed: unless `enabled` is explicitly false.
    #[must_use]
    pub fn attach_allowed(&self) -> bool {
        !matches!(self.enabled_setting(), Some(false))
    }

    /// These defaults with `enabled` named explicitly (as a file setting it).
    #[must_use]
    pub const fn with_configured_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self.enabled_named = Some(());
        self
    }
}

/// `[kiosk.defaults]` as written in a file: an absent `enabled` stays
/// distinguishable from one set to `false`.
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct KioskDefaultsFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    ssh_user: String,
    role: KioskRole,
    allow_detach: bool,
    token_ttl_secs: u64,
    one_shot: bool,
    sandbox: KioskSandboxMode,
}

impl Default for KioskDefaultsFile {
    fn default() -> Self {
        let defaults = KioskDefaultsConfig::default();
        Self {
            enabled: None,
            ssh_user: defaults.ssh_user,
            role: defaults.role,
            allow_detach: defaults.allow_detach,
            token_ttl_secs: defaults.token_ttl_secs,
            one_shot: defaults.one_shot,
            sandbox: defaults.sandbox,
        }
    }
}

impl From<KioskDefaultsConfig> for KioskDefaultsFile {
    fn from(config: KioskDefaultsConfig) -> Self {
        Self {
            enabled: config.enabled_setting(),
            ssh_user: config.ssh_user,
            role: config.role,
            allow_detach: config.allow_detach,
            token_ttl_secs: config.token_ttl_secs,
            one_shot: config.one_shot,
            sandbox: config.sandbox,
        }
    }
}

impl From<KioskDefaultsFile> for KioskDefaultsConfig {
    fn from(file: KioskDefaultsFile) -> Self {
        Self {
            enabled: file.enabled.unwrap_or(false),
            ssh_user: file.ssh_user,
            role: file.role,
            allow_detach: file.allow_detach,
            token_ttl_secs: file.token_ttl_secs,
            one_shot: file.one_shot,
            sandbox: file.sandbox,
            enabled_named: file.enabled.map(|_| ()),
        }
    }
}

/// Per-profile kiosk overrides.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[serde(default)]
pub struct KioskProfileConfig {
    /// Optional session name to attach when token omits a session override.
    pub session: Option<String>,
    /// Optional target name for attach routing.
    pub target: Option<String>,
    /// Override role for this profile.
    pub role: Option<KioskRole>,
    /// Override SSH user for this profile.
    pub ssh_user: Option<String>,
    /// Override detach policy for this profile.
    pub allow_detach: Option<bool>,
    /// Override token TTL in seconds for this profile.
    pub token_ttl_secs: Option<u64>,
    /// Override one-shot token behavior for this profile.
    pub one_shot: Option<bool>,
    /// Override sandbox mode for this profile.
    pub sandbox: Option<KioskSandboxMode>,
}

/// File output locations for generated kiosk assets.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(reload = "live")]
#[serde(default)]
pub struct KioskFilesConfig {
    /// Destination path for generated sshd include content.
    pub sshd_include_path: Option<PathBuf>,
    /// Destination directory for generated wrapper scripts.
    pub wrapper_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum KioskRole {
    #[default]
    Observer,
    Writer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum KioskSandboxMode {
    #[default]
    Auto,
    None,
    Container,
    Native,
}

/// Sandbox workflow defaults for cleanup and isolation operations.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "sandbox", reload = "live")]
#[serde(default)]
pub struct SandboxConfig {
    /// Cleanup policy defaults used by `bmux sandbox cleanup`.
    #[config_doc(nested)]
    pub cleanup: SandboxCleanupConfig,
}

/// Cleanup policy defaults for sandbox maintenance commands.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "sandbox.cleanup", reload = "live")]
#[serde(default)]
pub struct SandboxCleanupConfig {
    /// When true, cleanup removes only failed/aborted sandboxes.
    pub failed_only: bool,
    /// Minimum age in seconds before sandbox is eligible for cleanup.
    pub older_than_secs: u64,
    /// Default cleanup source scope.
    pub source: SandboxCleanupSource,
}

impl Default for SandboxCleanupConfig {
    fn default() -> Self {
        Self {
            failed_only: false,
            older_than_secs: 300,
            source: SandboxCleanupSource::All,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCleanupSource {
    SandboxCli,
    Playbook,
    RecordingVerify,
    #[default]
    All,
}

/// Local and remote connection target profiles used by `bmux connect` and
/// global command targeting.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "connections", reload = "live")]
#[serde(default)]
pub struct ConnectionsConfig {
    /// Default command target when `--target` is not passed.
    pub default_target: Option<String>,
    /// Named connection targets.
    #[config_doc(nested, map_key = "<name>")]
    pub targets: BTreeMap<String, ConnectionTargetConfig>,
    /// Most recently used targets (newest first).
    pub recent_targets: Vec<String>,
    /// Most recently used sessions per target (newest first).
    pub recent_sessions: BTreeMap<String, Vec<String>>,
}

/// A named connection target. Remote hosts are paired with `bmux connect --pair`
/// and saved by the connections plugin, not configured here; a configured target is
/// an alias for the local server.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[serde(default)]
pub struct ConnectionTargetConfig {
    /// Transport backend for this target.
    pub transport: ConnectionTransport,
}

/// Transport of a configured connection target.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionTransport {
    /// The local server.
    #[default]
    Local,
    /// A transport bmux no longer dials (`ssh`, `tls`, `iroh`). Such a target is
    /// refused with a pointer to pairing, never treated as local.
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum RecordingEventKindConfig {
    PaneInputRaw,
    PaneOutputRaw,
    ProtocolReplyRaw,
    PaneImage,
    ServerEvent,
    RequestStart,
    RequestDone,
    RequestError,
    Custom,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceRecordingLevel {
    #[default]
    Off,
    Basic,
    Detailed,
    Trace,
}

/// Diagnostic log sink mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLogModeConfig {
    /// Rotate logs into per-run segment directories.
    #[default]
    Segmented,
    /// Append all log output into a single file.
    Unified,
    /// Disable this diagnostic log sink.
    Off,
}

/// Client diagnostic event verbosity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClientDiagnosticLevel {
    /// Startup, rate, latency, backlog, and slow-path summaries only.
    #[default]
    Basic,
    /// More frequent timing summaries and renderer loop checkpoints.
    Detailed,
    /// High-volume diagnostic events; never includes raw pane I/O by default.
    Trace,
}

/// Runtime diagnostic log rotation and retention settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "logs", reload = "restart")]
#[serde(default)]
pub struct LogsConfig {
    /// Days to keep completed logs whose own section does not say. Unset: 14, and
    /// 7 for clients. 0 keeps them.
    pub retention_days: Option<u64>,
    /// Maximum disk usage in MiB of each kind of log (server, clients, other
    /// commands) whose own section does not say. Unset: 512 for the server, 256
    /// for clients, 64 for other commands. 0 sets no limit.
    pub max_total_mb: Option<usize>,
    /// Seconds between prunings in long-running processes, which also prune at
    /// their start and when a log file is full. 0 disables these.
    pub prune_interval_secs: u64,
    /// Server process diagnostic log settings.
    #[config_doc(nested)]
    pub server: ServerLogConfig,
    /// Attach/client process diagnostic log settings.
    #[config_doc(nested)]
    pub client: ClientLogConfig,
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            retention_days: None,
            max_total_mb: None,
            prune_interval_secs: 3600,
            server: ServerLogConfig::default(),
            client: ClientLogConfig::default(),
        }
    }
}

/// How much of one kind of log is kept. In each, 0 sets no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogLimits {
    /// The size in MiB at which a file is rotated.
    pub segment_mb: usize,
    /// Days to keep completed logs.
    pub retention_days: u64,
    /// The size in MiB of all files together.
    pub max_total_mb: usize,
}

impl LogsConfig {
    /// The limits of the server's logs.
    #[must_use]
    pub fn server_limits(&self) -> LogLimits {
        let server = &self.server;
        LogLimits {
            segment_mb: server.segment_mb,
            retention_days: server.retention_days.or(self.retention_days).unwrap_or(14),
            max_total_mb: server.max_total_mb.or(self.max_total_mb).unwrap_or(512),
        }
    }

    /// The limits of the logs of attached clients.
    #[must_use]
    pub fn client_limits(&self) -> LogLimits {
        let client = &self.client;
        LogLimits {
            segment_mb: client.segment_mb,
            retention_days: client.retention_days.or(self.retention_days).unwrap_or(7),
            max_total_mb: client.max_total_mb.or(self.max_total_mb).unwrap_or(256),
        }
    }

    /// The limits of the log that all other commands share.
    #[must_use]
    pub fn command_limits(&self) -> LogLimits {
        LogLimits {
            segment_mb: 8,
            retention_days: self.retention_days.unwrap_or(14),
            max_total_mb: self.max_total_mb.unwrap_or(64),
        }
    }
}

/// Server process diagnostic log settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "logs.server", reload = "restart")]
#[serde(default)]
pub struct ServerLogConfig {
    /// Sink mode: `segmented`, `unified`, or `off`.
    pub mode: DiagnosticLogModeConfig,
    /// Segment rotation size in MiB.
    pub segment_mb: usize,
    /// Days to keep completed logs. Unset: as `logs.retention_days` says.
    pub retention_days: Option<u64>,
    /// Maximum disk usage in MiB. Unset: as `logs.max_total_mb` says.
    pub max_total_mb: Option<usize>,
}

impl Default for ServerLogConfig {
    fn default() -> Self {
        Self {
            mode: DiagnosticLogModeConfig::Segmented,
            segment_mb: 16,
            retention_days: None,
            max_total_mb: None,
        }
    }
}

/// Attach/client process diagnostic log settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "logs.client", reload = "restart")]
#[serde(default)]
pub struct ClientLogConfig {
    /// Sink mode: `segmented`, `unified`, or `off`.
    pub mode: DiagnosticLogModeConfig,
    /// Diagnostic event verbosity.
    pub diagnostic_level: ClientDiagnosticLevel,
    /// Segment rotation size in MiB.
    pub segment_mb: usize,
    /// Days to keep completed logs. Unset: as `logs.retention_days` says.
    pub retention_days: Option<u64>,
    /// Maximum disk usage in MiB. Unset: as `logs.max_total_mb` says.
    pub max_total_mb: Option<usize>,
    /// Slow frame warning threshold in milliseconds.
    #[config_doc(reload = "live")]
    pub slow_frame_ms: u64,
    /// Slow terminal write warning threshold in milliseconds.
    #[config_doc(reload = "live")]
    pub slow_terminal_write_ms: u64,
    /// Metrics summary window in milliseconds.
    pub metrics_window_ms: u64,
}

impl Default for ClientLogConfig {
    fn default() -> Self {
        Self {
            mode: DiagnosticLogModeConfig::Segmented,
            diagnostic_level: ClientDiagnosticLevel::Basic,
            segment_mb: 8,
            retention_days: None,
            max_total_mb: None,
            slow_frame_ms: 50,
            slow_terminal_write_ms: 25,
            metrics_window_ms: 1000,
        }
    }
}

/// OS scheduling priority policy for bmux server and client processes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingMode {
    /// Automatically elevate bmux priority and isolate pane child processes so
    /// interactive input and rendering remain responsive under heavy CPU/IO load.
    #[default]
    Interactive,
    /// Leave process and thread scheduling at operating system defaults.
    OsDefault,
}

/// Automatic OS scheduling and child PTY priority isolation settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "performance.scheduling", reload = "restart")]
#[serde(default)]
pub struct SchedulingConfig {
    /// Process scheduling policy (`interactive` or `os_default`).
    pub mode: SchedulingMode,
    /// Target Unix nice adjustment for bmux processes when `mode = "interactive"`.
    /// Clamped safely to `-20..=0` and bounded by `RLIMIT_NICE` on Linux.
    pub nice_adjustment: i8,
    /// Reset spawned pane child PTY processes back to normal OS scheduling
    /// priority so workloads inside panes do not inherit elevated priority.
    pub isolate_pane_children: bool,
    /// On Linux, attempt to launch the background server daemon inside a
    /// `systemd-run --user --scope` unit, falling back silently to a direct
    /// spawn if unavailable.
    pub systemd_scope: bool,
}

impl Default for SchedulingConfig {
    fn default() -> Self {
        Self {
            mode: SchedulingMode::Interactive,
            nice_adjustment: -10,
            isolate_pane_children: true,
            systemd_scope: true,
        }
    }
}

impl SchedulingConfig {
    /// Minimum allowed Unix nice adjustment (`-20`, highest priority).
    pub const MIN_NICE_ADJUSTMENT: i8 = -20;
    /// Maximum allowed Unix nice adjustment (`0`, standard priority).
    pub const MAX_NICE_ADJUSTMENT: i8 = 0;

    /// Returns [`Self::nice_adjustment`] clamped safely to `-20..=0`.
    #[must_use]
    pub const fn clamped_nice_adjustment(&self) -> i8 {
        if self.nice_adjustment < Self::MIN_NICE_ADJUSTMENT {
            Self::MIN_NICE_ADJUSTMENT
        } else if self.nice_adjustment > Self::MAX_NICE_ADJUSTMENT {
            Self::MAX_NICE_ADJUSTMENT
        } else {
            self.nice_adjustment
        }
    }
}

/// Performance diagnostics capture and scheduling settings.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "performance", reload = "live")]
#[serde(default)]
pub struct PerformanceConfig {
    /// Capture verbosity for performance telemetry written into recording custom events.
    pub recording_level: PerformanceRecordingLevel,
    /// Aggregation window for periodic performance telemetry, in milliseconds.
    pub window_ms: u64,
    /// Maximum number of performance custom events emitted per second by a client/runtime.
    pub max_events_per_sec: u32,
    /// Maximum serialized performance payload bytes emitted per second by a client/runtime.
    pub max_payload_bytes_per_sec: usize,
    /// Automatic OS scheduling and child PTY priority isolation settings.
    #[config_doc(nested)]
    pub scheduling: SchedulingConfig,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            recording_level: PerformanceRecordingLevel::Off,
            window_ms: 1000,
            max_events_per_sec: 32,
            max_payload_bytes_per_sec: 64 * 1024,
            scheduling: SchedulingConfig::default(),
        }
    }
}

/// Session recording for terminal replay, debugging, and playbook generation.
///
/// Records pane I/O and lifecycle events to disk.
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "recording", reload = "restart")]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct RecordingConfig {
    /// Root directory for recording data.
    /// Supports `~`, `$VAR`, and `${VAR}` interpolation.
    /// Relative paths are resolved against the directory containing `bmux.toml`.
    pub dir: Option<PathBuf>,
    /// Enable hidden rolling recording by default when the server starts.
    ///
    /// Manual recordings (`bmux recording start/stop`) remain available even
    /// when this is false.
    pub enabled: bool,
    /// Capture pane input bytes (keystrokes sent to pane processes)
    pub capture_input: bool,
    /// Capture pane output bytes (terminal output from pane processes)
    pub capture_output: bool,
    /// Capture lifecycle and server events (pane creation, resize, close, etc.)
    pub capture_events: bool,
    /// Override rolling capture of pane input bytes.
    ///
    /// `None` falls back to `recording.capture_input`.
    pub rolling_capture_input: Option<bool>,
    /// Override rolling capture of pane output bytes.
    ///
    /// `None` falls back to `recording.capture_output`.
    pub rolling_capture_output: Option<bool>,
    /// Override rolling capture of lifecycle/custom events.
    ///
    /// `None` falls back to `recording.capture_events`.
    pub rolling_capture_events: Option<bool>,
    /// Enable rolling capture of protocol reply bytes.
    ///
    /// `None` defaults to `false`.
    pub rolling_capture_protocol_replies: Option<bool>,
    /// Enable rolling capture of extracted pane image payloads.
    ///
    /// `None` defaults to `false`.
    pub rolling_capture_images: Option<bool>,
    /// Explicit rolling event-kind allowlist. When non-empty, this takes
    /// precedence over rolling capture category booleans. Nothing records the
    /// `request_*` kinds any more: they are left out.
    pub rolling_event_kinds: Vec<RecordingEventKindConfig>,
    /// Rotate recording segments at approximately this size in MB
    pub segment_mb: usize,
    /// Retention period for completed recordings in days. Set to 0 to disable
    /// automatic pruning and keep recordings indefinitely.
    pub retention_days: u64,
    /// Enable hidden always-on rolling capture and retain at most this many
    /// seconds of recent events. Set to 0 to disable rolling capture.
    pub rolling_window_secs: u64,
    /// Automatically export stopped/cut user-initiated recordings as GIF.
    pub auto_export: bool,
    /// Directory for auto-exported GIFs.
    ///
    /// Supports `~`, `$VAR`, and `${VAR}` interpolation.
    /// Relative paths are resolved against the directory containing `bmux.toml`.
    /// When unset, GIFs are written next to the recording directory.
    pub auto_export_dir: Option<PathBuf>,
    /// Default settings for `recording export` rendering.
    #[config_doc(nested)]
    pub export: RecordingExportConfig,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            dir: None,
            enabled: true,
            capture_input: true,
            capture_output: true,
            capture_events: true,
            rolling_capture_input: None,
            rolling_capture_output: None,
            rolling_capture_events: None,
            rolling_capture_protocol_replies: None,
            rolling_capture_images: None,
            rolling_event_kinds: Vec::new(),
            segment_mb: 64,
            retention_days: 30,
            rolling_window_secs: 0,
            auto_export: false,
            auto_export_dir: None,
            export: RecordingExportConfig::default(),
        }
    }
}

pub const DEFAULT_RECORDING_EXPORT_FPS: u32 = 24;

/// Defaults for `recording export` rendering behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "recording.export", reload = "restart")]
#[serde(default)]
pub struct RecordingExportConfig {
    /// Target frames per second default for exports. GIF shows at most 50.
    pub fps: u32,
    /// What exports write. `auto` writes what the output file's extension names
    /// and GIF otherwise, so automatic exports stay GIF. `mp4` and `webm` need
    /// `ffmpeg`; without a working encoder a GIF is written instead.
    pub format: RecordingExportFormatSetting,
    /// Worker threads an export may use. `0` picks half the machine's cores.
    pub threads: u16,
    /// Video encoders to try, in order; the first that works is used. Entries
    /// are ffmpeg encoder names (`hevc_vaapi`, `libx264`) or groups: `nvenc`,
    /// `vaapi`, `videotoolbox`, `hardware`, `software`. Empty tries every
    /// encoder bmux knows, hardware first.
    pub video_encoders: Vec<String>,
    /// Video encoders never to run, named like `video_encoders`. An excluded
    /// encoder is not even tried out. GPUs in `rendering.exclude_adapters` are
    /// not used to encode either.
    pub video_encoders_exclude: Vec<String>,
    /// `sharp` keeps text exact: full colour resolution where the encoder has
    /// it, which some players refuse. `compatible` plays everywhere.
    pub video_quality: RecordingExportVideoQuality,
    /// GPU render node for VAAPI encoders (such as `/dev/dri/renderD128`). When
    /// unset, every node whose driver encodes through VAAPI is tried.
    pub vaapi_device: Option<PathBuf>,
    /// The `ffmpeg` that encodes video. When unset, the one on `PATH`.
    pub ffmpeg: Option<PathBuf>,
    /// Size of exported pixels as a percentage of the terminal's logical pixels:
    /// 100 exports at 1x however dense the recording display was (a Retina
    /// display records two device pixels per logical pixel), 200 matches a 2x
    /// display. Explicit cell sizes given to `recording export` take precedence.
    pub scale_percent: u16,
    /// Cursor rendering default for `recording export`.
    pub cursor: RecordingExportCursorMode,
    /// Cursor shape default for `recording export`.
    pub cursor_shape: RecordingExportCursorShape,
    /// Cursor blink default for `recording export`.
    pub cursor_blink: RecordingExportCursorBlinkMode,
    /// Cursor blink period default for `recording export`.
    pub cursor_blink_period_ms: u32,
    /// Cursor color default for `recording export` (`auto` or #RRGGBB).
    pub cursor_color: String,
    /// Cursor behavior profile default for `recording export`.
    pub cursor_profile: RecordingExportCursorProfile,
    /// Keep cursor solid after activity for this duration in milliseconds.
    /// `None` lets terminal profiles choose an emulator-specific default.
    pub cursor_solid_after_activity_ms: Option<u32>,
    /// Keep cursor solid after input activity for this duration in milliseconds.
    pub cursor_solid_after_input_ms: Option<u32>,
    /// Keep cursor solid after output activity for this duration in milliseconds.
    pub cursor_solid_after_output_ms: Option<u32>,
    /// Keep cursor solid after cursor movement activity for this duration in milliseconds.
    pub cursor_solid_after_cursor_ms: Option<u32>,
    /// Cursor paint mode default for `recording export`.
    pub cursor_paint_mode: RecordingExportCursorPaintMode,
    /// Cursor text mode default for `recording export`.
    pub cursor_text_mode: RecordingExportCursorTextMode,
    /// Cursor bar width default as a percent of cell width.
    pub cursor_bar_width_pct: u8,
    /// Cursor underline height default as a percent of cell height.
    pub cursor_underline_height_pct: u8,
    /// Palette source default for `recording export`.
    pub palette_source: RecordingExportPaletteSource,
    /// Default foreground override for `recording export` palette resolution.
    ///
    /// Accepts `auto`/empty to keep source-derived defaults, or a color value.
    pub palette_foreground: Option<String>,
    /// Default background override for `recording export` palette resolution.
    ///
    /// Accepts `auto`/empty to keep source-derived defaults, or a color value.
    pub palette_background: Option<String>,
    /// Default indexed color overrides for `recording export`.
    ///
    /// Entries must be `INDEX=COLOR` (for example `5=#bb78d9`).
    pub palette_colors: Vec<String>,
}

impl Default for RecordingExportConfig {
    fn default() -> Self {
        Self {
            fps: DEFAULT_RECORDING_EXPORT_FPS,
            format: RecordingExportFormatSetting::Auto,
            threads: 0,
            video_encoders: Vec::new(),
            video_encoders_exclude: Vec::new(),
            video_quality: RecordingExportVideoQuality::Sharp,
            vaapi_device: None,
            ffmpeg: None,
            scale_percent: 100,
            cursor: RecordingExportCursorMode::Auto,
            cursor_shape: RecordingExportCursorShape::Auto,
            cursor_blink: RecordingExportCursorBlinkMode::Auto,
            cursor_blink_period_ms: 500,
            cursor_color: "auto".to_string(),
            cursor_profile: RecordingExportCursorProfile::Auto,
            cursor_solid_after_activity_ms: None,
            cursor_solid_after_input_ms: None,
            cursor_solid_after_output_ms: None,
            cursor_solid_after_cursor_ms: None,
            cursor_paint_mode: RecordingExportCursorPaintMode::Auto,
            cursor_text_mode: RecordingExportCursorTextMode::Auto,
            cursor_bar_width_pct: 16,
            cursor_underline_height_pct: 12,
            palette_source: RecordingExportPaletteSource::Auto,
            palette_foreground: None,
            palette_background: None,
            palette_colors: Vec::new(),
        }
    }
}

impl RecordingExportConfig {
    #[must_use]
    pub const fn config_doc_values() -> &'static [&'static str] {
        &[]
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportFormatSetting {
    Auto,
    Gif,
    Mp4,
    Webm,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportVideoQuality {
    Sharp,
    Compatible,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorMode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorShape {
    Auto,
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorBlinkMode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorProfile {
    Auto,
    Ghostty,
    Generic,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorPaintMode {
    Auto,
    Invert,
    Fill,
    Outline,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportCursorTextMode {
    Auto,
    SwapFgBg,
    ForceContrast,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportPaletteSource {
    Auto,
    Recording,
    Terminal,
    Xterm,
}

/// Core session defaults: shell, scrollback depth, and server connection settings
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "general", reload = "restart")]
#[serde(default)]
pub struct GeneralConfig {
    /// Default interaction mode when starting bmux
    #[config_doc(values("normal", "insert", "visual", "command"))]
    pub default_mode: Mode,
    /// Enable mouse support for clicking to focus panes, scrolling through
    /// output, and dragging to resize pane borders
    #[config_doc(reload = "live")]
    pub mouse_support: bool,
    /// Default shell to launch in new panes. When unset, uses the SHELL
    /// environment variable or falls back to /bin/sh.
    pub default_shell: Option<String>,
    /// Maximum number of scrollback lines retained per pane. Must be at least 1.
    /// A pane's scrollback is also limited to 8 MiB as stored: at 190 columns about
    /// 29,000 full lines of plain text, or fewer when styles change often. Older
    /// lines are dropped first.
    pub scrollback_limit: usize,
    /// Server socket timeout in milliseconds. Must be at least 1.
    pub server_timeout: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_mode: Mode::Normal,
            mouse_support: true,
            default_shell: None,
            scrollback_limit: 10_000,
            server_timeout: 5_000,
        }
    }
}

/// Visual styling: pane borders and window titles
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "appearance", reload = "restart")]
#[serde(default)]
pub struct AppearanceConfig {
    /// Drawing style for pane borders. NONE hides borders entirely, giving
    /// panes the full terminal width.
    pub pane_border_style: BorderStyle,
    /// Display a title label in each pane's border showing the running
    /// process name
    pub show_pane_titles: bool,
    /// Format string for the outer terminal's title bar. Empty string leaves
    /// the title unset.
    pub window_title_format: String,
    /// Field arrangement for multi-field prompt forms. AUTO follows the
    /// requesting plugin's hint and otherwise uses COMPACT.
    #[config_doc(reload = "live")]
    pub prompt_form_layout: PromptFormLayoutSetting,
}

/// Field arrangement for multi-field prompt forms.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PromptFormLayoutSetting {
    /// Follow the requesting plugin's hint; compact when it gives none.
    #[default]
    Auto,
    /// One row per field with a right-aligned label column.
    Compact,
    /// Labels above bordered controls, with help text always shown.
    Stacked,
}

/// How pane history behaves while a client is in scrollback.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ScrollbackMode {
    /// Continue following live pane history while preserving the viewed
    /// position as new output arrives.
    #[default]
    Live,
    /// Pin an immutable pane-history snapshot for the duration of scrollback.
    Frozen,
}

/// Per-pane default scrollback mode selected from pane metadata.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.scrollback.pane_rules")]
#[serde(default)]
pub struct ScrollbackPaneRule {
    /// Optional wildcard pattern matched against the active pane command.
    pub match_command: Option<String>,
    /// Optional wildcard pattern matched against the pane name.
    pub match_name: Option<String>,
    /// Optional wildcard pattern matched against the pane shell.
    pub match_shell: Option<String>,
    /// Scrollback mode selected when every configured matcher succeeds.
    pub mode: ScrollbackMode,
}

/// Scrollback snapshot and per-pane mode behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.scrollback", reload = "live")]
#[serde(default)]
pub struct ScrollbackBehaviorConfig {
    /// Default scrollback mode. LIVE preserves current streaming behavior;
    /// FROZEN pins an immutable pane-history snapshot on entry.
    pub mode: ScrollbackMode,
    /// Maximum simultaneously frozen panes for one client. Zero is unlimited.
    pub max_frozen_panes: usize,
    /// Automatically leave frozen scrollback after this many seconds. Zero
    /// disables automatic unfreeze.
    pub auto_unfreeze_after: u64,
    /// Persist runtime per-pane mode overrides in the XDG state directory.
    pub persist_pane_modes: bool,
    /// Ordered per-pane defaults. The first rule whose configured matchers all
    /// succeed wins.
    #[config_doc(nested, list_index = "<index>")]
    pub pane_rules: Vec<ScrollbackPaneRule>,
}

impl Default for ScrollbackBehaviorConfig {
    fn default() -> Self {
        Self {
            mode: ScrollbackMode::Live,
            max_frozen_panes: 0,
            auto_unfreeze_after: 0,
            persist_pane_modes: true,
            pane_rules: Vec::new(),
        }
    }
}

/// Runtime behavior toggles for terminal protocol handling, layout persistence,
/// and build compatibility
#[derive(Debug, Clone, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "behavior", reload = "restart")]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct BehaviorConfig {
    /// Highlight panes in the status bar when they produce output while
    /// unfocused, so you can tell which panes have new activity
    pub visual_activity: bool,
    /// Which panes' bells ring this client's terminal. NONE ignores bells
    /// entirely. ANY rings for bells from any pane. CURRENT only rings for
    /// panes of the tab this client shows. OTHER only rings for panes of
    /// tabs it does not show.
    #[config_doc(reload = "live")]
    pub bell_action: BellAction,
    /// Automatically rename windows based on the currently running command
    /// in the focused pane
    pub automatic_rename: bool,
    /// Exit bmux when no tabs remain
    pub exit_empty: bool,
    /// Restore and persist the last local CLI runtime layout across sessions,
    /// so reattaching resumes where you left off
    pub restore_last_layout: bool,
    /// Prompt for confirmation before a destructive quit that clears
    /// persisted local runtime state
    pub confirm_quit_destroy: bool,
    /// Terminal type exposed to pane processes via the TERM environment
    /// variable. Common values: bmux-256color, xterm-256color, screen-256color.
    ///
    /// Panes are also told of 24-bit color (`COLORTERM=truecolor`), except where this names a
    /// terminal known to lack it: `dumb`, `ansi`, `linux` or a `vt` model such as `vt100`.
    pub pane_term: String,
    /// Enable per-shell runtime integration hooks that emit verbatim pane
    /// command and prompt metadata for resurrection.
    ///
    /// When disabled, bmux does not inject shell wrapper config/rc files and
    /// falls back to best-effort process inspection for command/cwd restore.
    pub pane_shell_integration: bool,
    /// What to do when the bmux terminfo entry is missing from the system.
    /// ask prompts before installing. always installs silently. never skips
    /// installation, which may degrade terminal rendering.
    #[config_doc(reload = "live")]
    pub terminfo_auto_install: TerminfoAutoInstall,
    /// Number of days to wait before prompting again after the user declines
    /// terminfo installation
    #[config_doc(reload = "live")]
    pub terminfo_prompt_cooldown_days: u64,
    /// What to do when the running server was built from a different version
    /// than the current CLI binary. ignore skips stale-build checks. warn
    /// connects with a warning message. error refuses to connect until the
    /// server is restarted.
    #[config_doc(reload = "live")]
    pub stale_build_action: StaleBuildAction,
    /// Enable the Kitty keyboard protocol for enhanced key reporting.
    /// When true, bmux negotiates enhanced keyboard mode with the outer
    /// terminal, allowing modified special keys like Ctrl+Enter to be
    /// correctly forwarded to pane programs, and key repeats and releases to
    /// reach pane programs that ask for them with the protocol.
    pub kitty_keyboard: bool,
    /// Enable semantic paste capture from an outer terminal. When enabled,
    /// bmux asks that terminal to report paste events separately.
    ///
    /// This defaults to true and requires the `bracketed-paste` Cargo feature.
    /// Disabling capture makes outer-terminal paste indistinguishable from
    /// typed terminal input, so pasted control bytes may be interpreted by
    /// keybindings. Native clipboard paste and delivery of existing semantic
    /// paste events remain available regardless of this setting or feature.
    /// Semantic paste is wrapped whenever the destination application requests
    /// DEC mode 2004, independently of outer-terminal capture.
    pub bracketed_paste: bool,
    /// How to restore pane content when hidden panes become visible again
    /// (e.g. after exiting zoom). SNAPSHOT re-fetches from the server for
    /// guaranteed accuracy. RETAIN keeps parsers in memory for instant restore.
    #[config_doc(reload = "live")]
    pub pane_restore_method: PaneRestoreMethod,
    /// Scrollback snapshot and per-pane mode behavior.
    #[config_doc(nested)]
    pub scrollback: ScrollbackBehaviorConfig,
    /// Mouse interaction settings for attach mode (focus/scroll gestures).
    #[config_doc(nested)]
    pub mouse: MouseBehaviorConfig,
    /// Attach renderer damage coalescing and fallback thresholds.
    #[config_doc(nested)]
    pub damage: DamageBehaviorConfig,
    /// Event burst coalescing controls for attach rendering.
    #[config_doc(nested)]
    pub event_coalescing: EventCoalescingBehaviorConfig,
    /// Terminal image protocol settings (Sixel, Kitty graphics, iTerm2).
    #[config_doc(nested)]
    pub images: ImageBehaviorConfig,
    /// Compression on connections to other machines.
    #[config_doc(nested)]
    pub compression: CompressionConfig,
    /// The colors panes report to programs that ask, and that Bterm draws
    /// cells in.
    #[config_doc(nested)]
    pub terminal_colors: TerminalColorsConfig,
    /// Pane text the attach client never shows: regular expressions whose
    /// matches are painted as `*` in every pane, one row at a time, so the
    /// text is never written to your terminal. A match must lie within one
    /// row, and text still arriving shows until the whole pattern matches.
    /// Example: `["AKIA[0-9A-Z]{16}"]` hides AWS access key ids. Empty (the
    /// default) changes nothing.
    pub redact_patterns: Vec<String>,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            visual_activity: false,
            bell_action: BellAction::Any,
            automatic_rename: false,
            exit_empty: false,
            restore_last_layout: true,
            confirm_quit_destroy: true,
            pane_term: "bmux-256color".to_string(),
            pane_shell_integration: true,
            terminfo_auto_install: TerminfoAutoInstall::Never,
            terminfo_prompt_cooldown_days: 7,
            stale_build_action: StaleBuildAction::Ignore,
            kitty_keyboard: true,
            bracketed_paste: true,
            pane_restore_method: PaneRestoreMethod::Snapshot,
            scrollback: ScrollbackBehaviorConfig::default(),
            mouse: MouseBehaviorConfig::default(),
            damage: DamageBehaviorConfig::default(),
            event_coalescing: EventCoalescingBehaviorConfig::default(),
            images: ImageBehaviorConfig::default(),
            compression: CompressionConfig::default(),
            terminal_colors: TerminalColorsConfig::default(),
            redact_patterns: Vec::new(),
        }
    }
}

/// Damage coalescing behavior for attach rendering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.damage", reload = "live")]
#[serde(default)]
pub struct DamageBehaviorConfig {
    /// Maximum damaged rectangles to track per surface before falling back to a full-surface repaint.
    pub max_rects: usize,
    /// Damaged cell-area percentage that triggers a full-surface repaint fallback.
    /// Must be 1 through 100.
    pub max_area_percent: u16,
    /// Draw a colored debug overlay around regions repainted by attach damage tracking.
    pub visualize: bool,
}

impl Default for DamageBehaviorConfig {
    fn default() -> Self {
        Self {
            max_rects: 64,
            max_area_percent: 60,
            visualize: false,
        }
    }
}

/// Attach event burst coalescing behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.event_coalescing", reload = "live")]
#[serde(default)]
pub struct EventCoalescingBehaviorConfig {
    /// Maximum ready server events to drain before rendering one attach frame.
    pub max_events_per_frame: usize,
}

impl Default for EventCoalescingBehaviorConfig {
    fn default() -> Self {
        Self {
            max_events_per_frame: 64,
        }
    }
}

fn validate_damage_behavior_config(damage: &DamageBehaviorConfig) -> Result<()> {
    if damage.max_rects == 0 {
        return Err(ConfigError::InvalidValue {
            field: "behavior.damage.max_rects".to_string(),
            value: "0".to_string(),
        });
    }

    if damage.max_area_percent == 0 || damage.max_area_percent > 100 {
        return Err(ConfigError::InvalidValue {
            field: "behavior.damage.max_area_percent".to_string(),
            value: damage.max_area_percent.to_string(),
        });
    }

    Ok(())
}

/// Mouse interaction behavior for attach mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.mouse", reload = "live")]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct MouseBehaviorConfig {
    /// Enable host mouse pointer shapes when the attached terminal supports OSC 22.
    /// Independent of mouse event capture and inner-program mouse reporting.
    pub pointer_shapes: bool,
    /// Master toggle for mouse handling in attach mode.
    pub enabled: bool,
    /// Focus pane when clicking inside it.
    pub focus_on_click: bool,
    /// How pane-area mouse clicks are routed between bmux and pane TUIs.
    pub click_propagation: MouseClickPropagation,
    /// Focus pane when hovering over it.
    pub focus_on_hover: bool,
    /// Hover dwell time before focus is applied.
    pub hover_delay_ms: u64,
    /// Route wheel scrolling to focused pane scrollback.
    pub scroll_scrollback: bool,
    /// How wheel events are routed between pane TUIs and bmux scrollback.
    pub wheel_propagation: MouseWheelPropagation,
    /// Number of scrollback lines per mouse wheel tick.
    pub scroll_lines_per_tick: u16,
    /// Exit scrollback mode automatically when wheel scrolling reaches bottom.
    pub exit_scrollback_on_bottom: bool,
    /// How wheel events behave in alternate-screen panes that have not requested mouse tracking.
    /// `cursor_keys` scrolls programs such as `less` and `man` by `scroll_lines_per_tick` lines,
    /// unless the program turned that off (mode 1007).
    pub alternate_screen_wheel: AlternateScreenWheelBehavior,
    /// What to do when a bmux-managed mouse selection drag is released: `select` keeps it,
    /// `copy` copies it too, `copy_and_exit` copies it and leaves it. `auto` is `copy` in a
    /// terminal, and `select` in a `bterm` window, which has a key that copies.
    pub selection_release: MouseSelectionReleaseBehavior,
    /// Resize panes by dragging shared pane borders.
    pub resize_borders: bool,
    /// Minimum interval in milliseconds between resize requests while dragging pane borders.
    /// Set to 0 to apply every drag event. Mouse release always applies the final position.
    pub resize_drag_throttle_ms: u64,
    /// Maximum interval in milliseconds between two clicks for them to count as
    /// a double-click (for example, to rename a status-bar tab inline).
    pub double_click_ms: u64,
    /// Optional mouse gesture overrides mapped to action names.
    ///
    /// Supported keys in the current core runtime are `click_left`,
    /// `hover_focus`, `scroll_up`, and `scroll_down`.
    /// Values use the same action naming format as keybindings, including
    /// built-in action names and `plugin:<id>:<command>`.
    pub gesture_actions: BTreeMap<String, String>,
}

impl Default for MouseBehaviorConfig {
    fn default() -> Self {
        Self {
            pointer_shapes: true,
            enabled: true,
            focus_on_click: true,
            click_propagation: MouseClickPropagation::default(),
            focus_on_hover: false,
            hover_delay_ms: 0,
            scroll_scrollback: true,
            wheel_propagation: MouseWheelPropagation::default(),
            scroll_lines_per_tick: 3,
            exit_scrollback_on_bottom: true,
            alternate_screen_wheel: AlternateScreenWheelBehavior::default(),
            selection_release: MouseSelectionReleaseBehavior::default(),
            resize_borders: true,
            resize_drag_throttle_ms: 32,
            double_click_ms: 400,
            gesture_actions: BTreeMap::new(),
        }
    }
}

/// The terminal palette panes report to programs and Bterm draws cells in.
///
/// What panes report to programs that ask (`OSC 10`, `OSC 11`, `OSC 4`) is what
/// Bterm draws default-colored and palette-colored cells in, so a program that
/// picks its colors from the background it detects picks them for what is
/// drawn. Colors are `#rrggbb` (or `#rgb`).
///
/// A default color not set here is reported as the attached terminal's own,
/// which `bmux attach` asks for when it starts, so that vim and others pick
/// light or dark by what is really behind them (Windows terminals are not
/// asked). Panes that use the theme's colors report the theme's instead.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.terminal_colors", reload = "restart")]
#[serde(default)]
pub struct TerminalColorsConfig {
    /// Default foreground color. Unset, the attached terminal's, or the pane
    /// terminal profile's (`#bfbfbf` for bmux) when that does not say.
    pub foreground: Option<String>,
    /// Default background color. Unset, the attached terminal's, or the pane
    /// terminal profile's (`#1a1a1a` for bmux) when that does not say.
    pub background: Option<String>,
    /// The 16 ANSI colors, in order (black, red, green, yellow, blue, magenta,
    /// cyan, white, then their bright versions); fewer leaves the rest at
    /// the defaults.
    pub palette: Vec<String>,
}

/// Terminal image protocol behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.images", reload = "restart")]
#[serde(default)]
pub struct ImageBehaviorConfig {
    /// Master switch for Sixel, Kitty graphics, and iTerm2 inline image
    /// support.  When false, image escape sequences are passed through to
    /// the host terminal without interception or registry tracking.
    pub enabled: bool,
    /// Maximum image payload size in bytes per image.  Images exceeding
    /// this limit are silently discarded to prevent memory exhaustion.
    pub max_image_bytes: u64,
    /// Maximum number of images kept in the registry per pane.  When this
    /// limit is reached, the oldest images are evicted (FIFO).
    pub max_images_per_pane: u32,
    /// Maximum bytes the images of one pane may hold together (0 = no
    /// per-pane limit).  The pane's oldest images are evicted first.
    pub max_pane_image_bytes: u64,
    /// Maximum bytes the images of every pane of a server may hold together
    /// (0 = no server-wide limit).  A pane that would exceed it gives up its
    /// own oldest images first.
    pub max_total_image_bytes: u64,
}

impl Default for ImageBehaviorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_image_bytes: 10 * 1024 * 1024, // 10 MiB
            max_images_per_pane: 100,
            max_pane_image_bytes: 32 * 1024 * 1024,   // 32 MiB
            max_total_image_bytes: 256 * 1024 * 1024, // 256 MiB
        }
    }
}

impl ImageBehaviorConfig {
    /// Config doc support — empty since this is a nested struct, not an enum.
    #[must_use]
    pub const fn config_doc_values() -> &'static [&'static str] {
        &[]
    }
}

/// What this machine compresses on connections to other machines. Local
/// connections are never compressed.
///
/// Both ends read their own configuration, and each can turn it off.
///
/// Default is `enabled = true`, `images = auto`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ConfigDoc)]
#[config_doc(section = "behavior.compression", reload = "restart")]
#[serde(default)]
pub struct CompressionConfig {
    /// Master switch.  When false, nothing is compressed on this machine's
    /// connections to and from other machines.
    pub enabled: bool,
    /// How images (Sixel, Kitty graphics, iTerm2) are compressed on top of
    /// that.  Images that are compressed already (such as PNG) are sent as
    /// they are.  `auto` selects zstd when both ends have it.
    pub images: CompressionMode,
    /// Zstd compression level for image payloads (1-19, ignored for lz4).
    /// Level 1 is fastest (~500 MB/s), level 3 (default) balances speed and
    /// ratio, level 9+ gives diminishing returns.
    pub level: i32,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            images: CompressionMode::Auto,
            level: 3,
        }
    }
}

impl CompressionConfig {
    /// Config doc support.
    #[must_use]
    pub const fn config_doc_values() -> &'static [&'static str] {
        &[]
    }

    /// These settings as this end's part of a connection's handshake.
    #[must_use]
    pub const fn policy(&self) -> bmux_ipc::compression_policy::CompressionPolicy {
        use bmux_ipc::compression_policy::{CompressionPolicy, PayloadCompression};
        CompressionPolicy {
            enabled: self.enabled,
            payloads: match self.images {
                CompressionMode::None => PayloadCompression::None,
                CompressionMode::Auto => PayloadCompression::Auto,
                CompressionMode::Zstd => PayloadCompression::Zstd,
                CompressionMode::Lz4 => PayloadCompression::Lz4,
            },
        }
    }
}

/// Compression algorithm selection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompressionMode {
    /// No compression.
    None,
    /// Select the best available algorithm automatically.
    #[default]
    Auto,
    /// Use zstd compression.
    Zstd,
    /// Use lz4 compression.
    Lz4,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum MouseClickPropagation {
    FocusOnly,
    ForwardOnly,
    #[default]
    FocusAndForward,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum MouseWheelPropagation {
    #[default]
    Auto,
    ForwardOnly,
    ScrollbackOnly,
    ForwardAndScrollback,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum AlternateScreenWheelBehavior {
    #[default]
    CursorKeys,
    Ignore,
    ForwardOnly,
    ScrollbackOnly,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum MouseSelectionReleaseBehavior {
    /// `Copy` in a terminal. `Select` in a `bterm` window, which has a key that copies.
    #[default]
    Auto,
    Select,
    Copy,
    CopyAndExit,
}

impl MouseBehaviorConfig {
    #[must_use]
    pub const fn config_doc_values() -> &'static [&'static str] {
        &[]
    }

    #[must_use]
    pub const fn effective_click_propagation(&self) -> MouseClickPropagation {
        if !self.focus_on_click {
            return MouseClickPropagation::ForwardOnly;
        }
        self.click_propagation
    }

    #[must_use]
    pub const fn effective_wheel_propagation(&self) -> MouseWheelPropagation {
        match (self.wheel_propagation, self.scroll_scrollback) {
            (
                MouseWheelPropagation::Auto
                | MouseWheelPropagation::ScrollbackOnly
                | MouseWheelPropagation::ForwardAndScrollback,
                false,
            ) => MouseWheelPropagation::ForwardOnly,
            (other, _) => other,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum StaleBuildAction {
    #[default]
    Ignore,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TerminfoAutoInstall {
    Ask,
    Always,
    #[default]
    Never,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PaneRestoreMethod {
    /// Re-fetch full pane content from the server ring buffer when panes
    /// become visible again (e.g. after unzoom). Most robust — always correct.
    #[default]
    Snapshot,
    /// Keep hidden pane terminal parsers alive in client memory. Instant
    /// restore with no network cost, but content may appear briefly stale
    /// until incremental output catches up.
    Retain,
}

/// Settings for multiple clients attached to the same session, controlling
/// independent views and mode synchronization
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "multi_client", reload = "restart")]
#[serde(default)]
pub struct MultiClientConfig {
    /// Allow clients to have independent views of the same session, with
    /// separate focused panes and scroll positions
    pub allow_independent_views: bool,
    /// When true, new clients automatically track the leader client's focused
    /// pane and scroll position. When false, clients start with an independent view.
    #[config_doc(reload = "live")]
    pub default_follow_mode: bool,
    /// Maximum number of clients that can attach to a single session.
    /// Set to 0 for unlimited.
    pub max_clients_per_session: usize,
    /// When true, switching interaction modes (e.g. Normal to Insert) on one
    /// client applies to all attached clients in the same session
    pub sync_client_modes: bool,
}

/// Plugin discovery, enablement, and per-plugin settings. Bundled plugins are
/// enabled by default unless their manifest marks them as opt-in.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(section = "plugins", reload = "restart")]
#[serde(default)]
pub struct PluginConfig {
    /// Plugin IDs to enable in addition to the bundled defaults. Bundled
    /// plugins are enabled automatically unless their manifest marks them as
    /// opt-in; explicitly listing an opt-in bundled plugin enables it.
    pub enabled: Vec<String>,
    /// Plugin IDs to explicitly disable, including bundled ones. Overrides
    /// both bundled defaults and the enabled list.
    pub disabled: Vec<String>,
    /// Additional directories to scan for plugin binaries beyond the default
    /// plugin search path.
    /// Supports `~`, `$VAR`, and `${VAR}` interpolation.
    pub search_paths: Vec<PathBuf>,
    /// Explicit implementation selection keyed by logical plugin ID. Omitted
    /// IDs prefer the bundled implementation. Dynamic selections name one exact
    /// manifest; failure never falls back to another artifact. Selection does
    /// not enable an otherwise opt-in plugin.
    pub sources: BTreeMap<String, PluginSourceConfig>,
    /// Per-plugin settings keyed by plugin ID. Each plugin defines its own
    /// accepted keys and values. Plugins that declare `live-settings` take
    /// changes while they run. For other running plugins:
    pub settings: BTreeMap<String, bmux_toml::Value>,
    /// Command routing policy for plugin ownership and startup validation.
    #[config_doc(nested)]
    pub routing: PluginRoutingPolicyConfig,
}

/// Startup packaging choice, independent of plugin enablement and settings.
///
/// Example: `[plugins.sources."example.plugin"]` with `source = "dynamic"`
/// and `manifest = "/opt/example/plugin.toml"`. Relative manifest paths resolve
/// from the startup working directory, like additional plugin search paths.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum PluginSourceConfig {
    /// Require the implementation compiled into this executable.
    Bundled,
    /// Load only the implementation described by this manifest.
    Dynamic { manifest: PathBuf },
}

impl<'de> Deserialize<'de> for PluginSourceConfig {
    // The empty enum is the field list serde's derive generates for `Bundled {}`.
    #[allow(clippy::empty_enums)]
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        // Serde's internally tagged unit variants discard remaining fields.
        // An empty struct variant instead validates the complete selected shape,
        // so bundled selection cannot silently ignore a dynamic artifact path.
        #[derive(Deserialize)]
        #[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
        enum Source {
            Bundled {},
            Dynamic { manifest: PathBuf },
        }
        Ok(match Source::deserialize(deserializer)? {
            Source::Bundled {} => Self::Bundled,
            Source::Dynamic { manifest } => Self::Dynamic { manifest },
        })
    }
}

/// Command routing policy for plugin CLI ownership.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[config_doc(reload = "restart")]
#[serde(default)]
pub struct PluginRoutingPolicyConfig {
    /// Conflict behavior when multiple plugins claim overlapping command ownership.
    pub conflict_mode: PluginRoutingConflictMode,
    /// Required namespace claims that must be satisfied at startup.
    #[config_doc(nested, list_index = "<index>")]
    pub required_namespaces: Vec<RequiredNamespaceClaim>,
    /// Required path claims that must be satisfied at startup.
    #[config_doc(nested, list_index = "<index>")]
    pub required_paths: Vec<RequiredPathClaim>,
}

impl PluginRoutingPolicyConfig {
    #[must_use]
    pub const fn config_doc_values() -> &'static [&'static str] {
        &[]
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, ConfigDocEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginRoutingConflictMode {
    #[default]
    FailStartup,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[serde(default)]
pub struct RequiredNamespaceClaim {
    /// Namespace segment that must be owned by a plugin.
    pub namespace: String,
    /// Optional owner plugin ID; when omitted, any plugin may own the namespace.
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, ConfigDoc)]
#[serde(default)]
pub struct RequiredPathClaim {
    /// Command path that must be owned by a plugin.
    pub path: Vec<String>,
    /// Optional owner plugin ID; when omitted, any plugin may own the path.
    pub owner: Option<String>,
}

/// Border style for panes
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, ConfigDocEnum)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BorderStyle {
    #[default]
    Single,
    Double,
    Rounded,
    Thick,
    None,
}

/// Bell action behavior
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, ConfigDocEnum)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BellAction {
    None,
    #[default]
    Any,
    Current,
    Other,
}

impl BmuxConfig {
    /// Every plugin's settings as plugins receive them: `plugins.settings`,
    /// plus the plugin settings older top-level options imply when the
    /// plugin's own table does not set them (`behavior.restore_last_layout
    /// = false` disables the snapshot plugin, `bmux.snapshot`'s `enabled`).
    #[must_use]
    pub fn plugin_settings_map(&self) -> BTreeMap<String, bmux_toml::Value> {
        let mut settings = self.plugins.settings.clone();
        if !self.behavior.restore_last_layout {
            let snapshot = settings
                .entry("bmux.snapshot".to_owned())
                .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
            if let bmux_toml::Value::Table(table) = snapshot {
                table
                    .entry("enabled".to_owned())
                    .or_insert(bmux_toml::Value::Boolean(false));
            }
        }
        settings
    }

    /// One plugin's settings as it receives them; see
    /// [`Self::plugin_settings_map`].
    #[must_use]
    pub fn plugin_settings(&self, plugin_id: &str) -> Option<bmux_toml::Value> {
        self.plugin_settings_map().remove(plugin_id)
    }

    const fn is_env_var_start(ch: char) -> bool {
        ch == '_' || ch.is_ascii_alphabetic()
    }

    const fn is_env_var_continue(ch: char) -> bool {
        ch == '_' || ch.is_ascii_alphanumeric()
    }

    fn is_valid_env_var_name(name: &str) -> bool {
        let mut chars = name.chars();
        match chars.next() {
            Some(first) if Self::is_env_var_start(first) => chars.all(Self::is_env_var_continue),
            _ => false,
        }
    }

    fn expand_home_prefix(input: &str) -> (String, bool) {
        Self::expand_home_prefix_with_home(input, switchy::fs::directories::home_dir())
    }

    fn expand_home_prefix_with_home(input: &str, home: Option<PathBuf>) -> (String, bool) {
        let Some(rest) = input.strip_prefix('~') else {
            return (input.to_string(), false);
        };
        if !(rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\')) {
            return (input.to_string(), false);
        }
        let Some(home) = home else {
            return (input.to_string(), true);
        };
        let mut expanded = home.to_string_lossy().into_owned();
        expanded.push_str(rest);
        (expanded, false)
    }

    fn expand_env_tokens(input: &str) -> (String, Vec<String>) {
        Self::expand_env_tokens_with_lookup(input, switchy_env::var_os)
    }

    fn expand_env_tokens_with_lookup(
        input: &str,
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> (String, Vec<String>) {
        let chars: Vec<char> = input.chars().collect();
        let mut output = String::with_capacity(input.len());
        let mut unresolved = Vec::new();
        let mut index = 0usize;

        while let Some(ch) = chars.get(index).copied() {
            if ch != '$' {
                output.push(ch);
                index += 1;
                continue;
            }

            let Some(next) = chars.get(index + 1).copied() else {
                output.push('$');
                index += 1;
                continue;
            };

            if next == '$' {
                output.push('$');
                index += 2;
                continue;
            }

            if next == '{' {
                let mut end = index + 2;
                while end < chars.len() && chars[end] != '}' {
                    end += 1;
                }
                if end >= chars.len() {
                    output.push('$');
                    index += 1;
                    continue;
                }

                let name: String = chars[(index + 2)..end].iter().collect();
                if Self::is_valid_env_var_name(&name) {
                    if let Some(value) = lookup(&name) {
                        output.push_str(&value.to_string_lossy());
                    } else {
                        output.push_str("${");
                        output.push_str(&name);
                        output.push('}');
                        if !unresolved.contains(&name) {
                            unresolved.push(name);
                        }
                    }
                } else {
                    output.push_str("${");
                    output.push_str(&name);
                    output.push('}');
                }
                index = end + 1;
                continue;
            }

            if Self::is_env_var_start(next) {
                let mut end = index + 2;
                while end < chars.len() && Self::is_env_var_continue(chars[end]) {
                    end += 1;
                }

                let name: String = chars[(index + 1)..end].iter().collect();
                if let Some(value) = lookup(&name) {
                    output.push_str(&value.to_string_lossy());
                } else {
                    output.push('$');
                    output.push_str(&name);
                    if !unresolved.contains(&name) {
                        unresolved.push(name);
                    }
                }
                index = end;
                continue;
            }

            output.push('$');
            index += 1;
        }

        (output, unresolved)
    }

    fn interpolate_path_tokens(value: &std::path::Path, field: &str) -> (PathBuf, Vec<String>) {
        let input = value.to_string_lossy().into_owned();
        let (home_expanded, home_unresolved) = Self::expand_home_prefix(&input);
        let (expanded, unresolved_vars) = Self::expand_env_tokens(&home_expanded);

        let mut warnings = Vec::new();
        if home_unresolved {
            warnings.push(format!(
                "could not expand ~ in {field}; home directory is unavailable, keeping literal path"
            ));
        }
        for var in unresolved_vars {
            warnings.push(format!(
                "unresolved env var {var} in {field}; keeping literal token"
            ));
        }
        (PathBuf::from(expanded), warnings)
    }

    fn interpolate_optional_path_field(
        value: &mut Option<PathBuf>,
        field: &str,
        warnings: &mut Vec<String>,
    ) {
        if let Some(path) = value {
            let (expanded, field_warnings) = Self::interpolate_path_tokens(path.as_path(), field);
            *path = expanded;
            warnings.extend(field_warnings);
        }
    }

    fn interpolate_path_fields(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();

        Self::interpolate_optional_path_field(
            &mut self.recording.dir,
            "recording.dir",
            &mut warnings,
        );
        Self::interpolate_optional_path_field(
            &mut self.recording.auto_export_dir,
            "recording.auto_export_dir",
            &mut warnings,
        );

        for (index, search_path) in self.plugins.search_paths.iter_mut().enumerate() {
            let field = format!("plugins.search_paths[{index}]");
            let (expanded, field_warnings) =
                Self::interpolate_path_tokens(search_path.as_path(), &field);
            *search_path = expanded;
            warnings.extend(field_warnings);
        }

        for (plugin_id, source) in &mut self.plugins.sources {
            if let PluginSourceConfig::Dynamic { manifest } = source {
                let field = format!("plugins.sources.{plugin_id}.manifest");
                let (expanded, field_warnings) = Self::interpolate_path_tokens(manifest, &field);
                *manifest = expanded;
                warnings.extend(field_warnings);
            }
        }

        warnings
    }

    fn resolve_relative_to_config_dir(paths: &ConfigPaths, value: &std::path::Path) -> PathBuf {
        if switchy_fs::is_absolute(value) {
            return value.to_path_buf();
        }
        let base = paths
            .config_file()
            .parent()
            .map_or_else(|| paths.config_dir.clone(), std::path::Path::to_path_buf);
        base.join(value)
    }

    fn env_path_override(name: &str) -> Option<PathBuf> {
        let raw = switchy_env::var_os(name)?;
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        if switchy_fs::is_absolute(&path) {
            return Some(path);
        }
        match switchy_env::current_dir() {
            Ok(cwd) => Some(cwd.join(path)),
            Err(_) => Some(path),
        }
    }

    #[must_use]
    pub fn attach_mouse_config(&self) -> MouseBehaviorConfig {
        let defaults = MouseBehaviorConfig::default();
        if self.behavior.mouse == defaults
            && self.general.mouse_support != GeneralConfig::default().mouse_support
        {
            let mut mapped = self.behavior.mouse.clone();
            mapped.enabled = self.general.mouse_support;
            return mapped;
        }
        self.behavior.mouse.clone()
    }

    /// Resolve the effective recordings directory.
    ///
    /// If `recording.dir` is set and relative, it is resolved relative to the
    /// directory that contains the active `bmux.toml`.
    #[must_use]
    pub fn recordings_dir(&self, paths: &ConfigPaths) -> PathBuf {
        if let Some(override_path) = Self::env_path_override(RECORDINGS_DIR_OVERRIDE_ENV) {
            return override_path;
        }
        self.recording.dir.as_deref().map_or_else(
            || paths.recordings_dir(),
            |dir| Self::resolve_relative_to_config_dir(paths, dir),
        )
    }

    /// Resolve `recording.auto_export_dir` if configured.
    #[must_use]
    pub fn recording_auto_export_dir(&self, paths: &ConfigPaths) -> Option<PathBuf> {
        self.recording
            .auto_export_dir
            .as_deref()
            .map(|path| Self::resolve_relative_to_config_dir(paths, path))
    }

    /// Load configuration from default location
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load() -> Result<Self> {
        let paths = ConfigPaths::default();
        Self::load_from_path(&paths.config_file())
    }

    /// Load configuration and include composition resolution metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_resolution() -> Result<(Self, CompositionResolution)> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_resolution(&paths.config_file(), None)
    }

    /// Return the layered, untyped configuration for a private configuration snapshot.
    ///
    /// Unknown plugin settings are preserved. Relative paths retain their meaning
    /// only when the consumer preserves the original working directory.
    ///
    /// # Errors
    /// Returns an error if any configuration layer cannot be read or parsed.
    pub fn snapshot_raw_configuration() -> Result<bmux_toml::Value> {
        merged_raw_config_value_with_overrides(
            &ConfigPaths::default().config_file(),
            Some(&ConfigLoadOverrides::for_process()),
        )
        .map(|value| value.unwrap_or_else(|| bmux_toml::Value::Table(bmux_toml::Table::new())))
    }

    /// Load layered configuration with explicit overrides.
    ///
    /// # Errors
    /// Returns an error if a configuration layer cannot be read or parsed.
    pub fn load_with_overrides(overrides: &ConfigLoadOverrides) -> Result<Self> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_overrides(&paths.config_file(), overrides)
    }

    /// Load configuration from explicitly-provided paths with layered overrides.
    ///
    /// Prefer this entry point from slot-aware callers so that the slot's
    /// `config_file()` is used as the primary layer.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_paths_and_overrides(
        paths: &ConfigPaths,
        overrides: &ConfigLoadOverrides,
    ) -> Result<Self> {
        Self::load_from_path_with_overrides(&paths.config_file(), overrides)
    }

    /// Load only the explicitly selected runtime's configuration layers.
    ///
    /// Unlike legacy discovered loading, this never reads process-scoped overrides,
    /// ambient `BMUX_CONFIG`, or the default runtime's mutable overlay. Precedence
    /// is base, primary, selected state overlay, explicit environment overlay, CLI.
    /// Missing optional base/primary/state files are allowed; selected overlay
    /// files must exist. The caller owns capture of environment-derived overrides.
    ///
    /// # Errors
    /// Returns an error when an explicitly selected overlay is missing or any
    /// selected configuration layer cannot be read, parsed, or resolved.
    pub fn load_isolated_with_paths_and_overrides(
        paths: &ConfigPaths,
        overrides: &ConfigLoadOverrides,
    ) -> Result<Self> {
        let mut merged = bmux_toml::Value::Table(bmux_toml::Table::new());
        let mut loaded_any = false;
        let optional_paths = [
            overrides.base_config_path.clone(),
            Some(paths.config_file()),
            Some(paths.state_config_file()),
        ];
        for path in optional_paths.into_iter().flatten() {
            if switchy_fs::exists(&path) {
                merge_toml_value(&mut merged, load_toml_file(&path)?);
                loaded_any = true;
            }
        }
        for path in [&overrides.env_config_path, &overrides.cli_config_path]
            .into_iter()
            .flatten()
        {
            if !switchy_fs::exists(path) {
                return Err(ConfigError::FileNotFound { path: path.clone() });
            }
            merge_toml_value(&mut merged, load_toml_file(path)?);
            loaded_any = true;
        }
        let (config, _) =
            Self::load_from_raw_value_with_resolution(loaded_any.then_some(merged), None)?;
        Ok(config)
    }

    /// Load configuration and include composition metadata using explicit overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_resolution_and_overrides(
        overrides: &ConfigLoadOverrides,
    ) -> Result<(Self, CompositionResolution)> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_resolution_and_overrides(&paths.config_file(), None, overrides)
    }

    /// Load configuration for a scoped target using default paths and explicit overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if any config file cannot be read or parsed.
    pub fn load_for_scope_with_overrides(
        request: &ScopedConfigLoadRequest,
        overrides: &ConfigLoadOverrides,
    ) -> Result<Self> {
        let paths = ConfigPaths::default();
        Self::load_from_path_for_scope_with_overrides(&paths.config_file(), overrides, request)
    }

    /// Load configuration for a scoped target using default paths.
    ///
    /// # Errors
    ///
    /// Returns an error if any config file cannot be read or parsed.
    pub fn load_for_scope(request: &ScopedConfigLoadRequest) -> Result<Self> {
        Self::load_for_scope_with_overrides(request, &ConfigLoadOverrides::default())
    }

    /// Load configuration while forcing a specific active composition profile.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_forced_profile(profile_id: &str) -> Result<(Self, CompositionResolution)> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_resolution(&paths.config_file(), Some(profile_id))
    }

    /// Load configuration and include layer-by-layer composition explain data.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_explain(profile_id: Option<&str>) -> Result<(Self, CompositionExplain)> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_explain(&paths.config_file(), profile_id)
    }

    /// Load configuration and explain data using explicit overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_with_explain_and_overrides(
        profile_id: Option<&str>,
        overrides: &ConfigLoadOverrides,
    ) -> Result<(Self, CompositionExplain)> {
        let paths = ConfigPaths::default();
        Self::load_from_path_with_explain_and_overrides(&paths.config_file(), profile_id, overrides)
    }

    /// Load configuration from a specific path
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path(path: &std::path::Path) -> Result<Self> {
        let (config, _resolution) = Self::load_from_path_with_resolution(path, None)?;
        Ok(config)
    }

    /// Load configuration from a specific path using explicit layered overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path_with_overrides(
        path: &std::path::Path,
        overrides: &ConfigLoadOverrides,
    ) -> Result<Self> {
        let (config, _resolution) =
            Self::load_from_path_with_resolution_and_overrides(path, None, overrides)?;
        Ok(config)
    }

    /// Load configuration for a scoped target from a specific path using explicit overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if any config file cannot be read or parsed.
    pub fn load_from_path_for_scope_with_overrides(
        path: &std::path::Path,
        overrides: &ConfigLoadOverrides,
        request: &ScopedConfigLoadRequest,
    ) -> Result<Self> {
        let (config, _resolution) = Self::load_from_path_for_scope_with_resolution_and_overrides(
            path, None, overrides, request,
        )?;
        Ok(config)
    }

    /// Explain scoped config source discovery and composition for a target.
    ///
    /// # Errors
    ///
    /// Returns an error if any config file cannot be read or parsed.
    pub fn explain_from_path_for_scope_with_overrides(
        path: &std::path::Path,
        forced_profile: Option<&str>,
        overrides: &ConfigLoadOverrides,
        request: &ScopedConfigLoadRequest,
    ) -> Result<(Self, ScopedConfigExplain)> {
        let raw_value = merged_raw_config_value_for_scope(path, Some(overrides), request)?;
        let (config, resolution) =
            Self::load_from_raw_value_with_resolution(raw_value, forced_profile)?;
        let mut sources = Vec::new();
        if switchy_fs::exists(path) {
            sources.push(ScopedConfigSource {
                path: path.to_path_buf(),
                applied: true,
                scopes: vec!["global".to_string()],
            });
        }
        if let Some(cwd) = request.target.cwd_path() {
            for document in
                ConfigFamily::capture_ancestors(&cwd, &request.local_config_filename, path)?
                    .documents
            {
                let Some(mut local_value) = document.value else {
                    continue;
                };
                strip_local_document_keys(&mut local_value, &request.local_denied_keys);
                let (overlay, scopes) =
                    scoped_local_overlay_for_target_with_scopes(local_value, &request.target)?;
                sources.push(ScopedConfigSource {
                    path: document.source.path,
                    applied: overlay.is_some(),
                    scopes,
                });
            }
        }
        Ok((
            config,
            ScopedConfigExplain {
                target_scope: normalize_scope_name(&request.target.name),
                cwd: request.target.cwd_path(),
                global_config_path: path.to_path_buf(),
                local_config_filename: request.local_config_filename.clone(),
                sources,
                resolution,
            },
        ))
    }

    /// Load configuration from a specific path and return composition metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path_with_resolution(
        path: &std::path::Path,
        forced_profile: Option<&str>,
    ) -> Result<(Self, CompositionResolution)> {
        Self::load_from_path_with_resolution_and_overrides(
            path,
            forced_profile,
            &ConfigLoadOverrides::default(),
        )
    }

    /// Load configuration from a specific path and return composition metadata with overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path_with_resolution_and_overrides(
        path: &std::path::Path,
        forced_profile: Option<&str>,
        overrides: &ConfigLoadOverrides,
    ) -> Result<(Self, CompositionResolution)> {
        Self::load_from_raw_value_with_resolution(
            merged_raw_config_value_with_overrides(path, Some(overrides))?,
            forced_profile,
        )
    }

    /// Load configuration for a scoped target from a specific path with explicit overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if any config file cannot be read or parsed.
    pub fn load_from_path_for_scope_with_resolution_and_overrides(
        path: &std::path::Path,
        forced_profile: Option<&str>,
        overrides: &ConfigLoadOverrides,
        request: &ScopedConfigLoadRequest,
    ) -> Result<(Self, CompositionResolution)> {
        Self::load_from_raw_value_with_resolution(
            merged_raw_config_value_for_scope(path, Some(overrides), request)?,
            forced_profile,
        )
    }

    fn load_from_raw_value_with_resolution(
        raw_value: Option<bmux_toml::Value>,
        forced_profile: Option<&str>,
    ) -> Result<(Self, CompositionResolution)> {
        let Some(mut raw_value) = raw_value else {
            return Ok((
                Self::default(),
                CompositionResolution {
                    selected_profile: None,
                    selected_profile_source: None,
                    matched_auto_select_index: None,
                    layer_order: vec!["defaults".to_string(), "config".to_string()],
                    available_profiles: built_in_composition_profiles().keys().cloned().collect(),
                },
            ));
        };
        apply_forced_profile(&mut raw_value, forced_profile)?;
        let (resolved_value, resolution) = resolve_composed_config_value(&raw_value)?;
        Self::deserialize_resolved_value(resolved_value).map(|config| (config, resolution))
    }

    /// Deserialize a composition-free BMUX snapshot without source discovery.
    /// Defaults, path-token interpolation, repairs and validation match loading.
    ///
    /// # Errors
    /// Returns an error for malformed or invalid BMUX configuration.
    pub fn from_resolved_raw_value(resolved_value: bmux_toml::Value) -> Result<Self> {
        let mut defaults =
            bmux_toml::to_value(&Self::default()).map_err(|error| ConfigError::ParseError {
                error: format!("failed to serialize default config: {error}"),
            })?;
        reject_removed_presentation_settings(&resolved_value, "")?;
        merge_toml_value(&mut defaults, resolved_value);
        Self::deserialize_resolved_value(defaults)
    }

    fn deserialize_resolved_value(resolved_value: bmux_toml::Value) -> Result<Self> {
        let snapshot = is_startup_snapshot(&resolved_value)?;
        let mut config: Self = bmux_toml::from_value(resolved_value).map_err(|e| {
            if snapshot {
                startup_snapshot_error()
            } else {
                ConfigError::ParseError {
                    error: format!("failed to deserialize resolved config: {e}"),
                }
            }
        })?;

        if !snapshot {
            let interpolation_warnings = config.interpolate_path_fields();
            for warning in interpolation_warnings {
                switchy_process::eprintln!("bmux warning: {warning}");
            }
        }

        let repaired_fields = config.sanitize_invalid_values();
        if !snapshot {
            for warning in &repaired_fields {
                switchy_process::eprintln!("bmux warning: repaired invalid config value {warning}");
            }
        }

        config.validate().map_err(|error| {
            if snapshot {
                startup_snapshot_error()
            } else {
                error
            }
        })?;
        Ok(config)
    }

    /// Load configuration from a specific path with layer-by-layer explain data.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path_with_explain(
        path: &std::path::Path,
        forced_profile: Option<&str>,
    ) -> Result<(Self, CompositionExplain)> {
        Self::load_from_path_with_explain_and_overrides(
            path,
            forced_profile,
            &ConfigLoadOverrides::default(),
        )
    }

    /// Load configuration from a specific path with layer-by-layer explain data and overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be read or parsed.
    pub fn load_from_path_with_explain_and_overrides(
        path: &std::path::Path,
        forced_profile: Option<&str>,
        overrides: &ConfigLoadOverrides,
    ) -> Result<(Self, CompositionExplain)> {
        let Some(mut raw_value) = merged_raw_config_value_with_overrides(path, Some(overrides))?
        else {
            let resolution = CompositionResolution {
                selected_profile: None,
                selected_profile_source: None,
                matched_auto_select_index: None,
                layer_order: vec!["defaults".to_string(), "config".to_string()],
                available_profiles: built_in_composition_profiles().keys().cloned().collect(),
            };
            return Ok((
                Self::default(),
                CompositionExplain {
                    resolution,
                    applied_layers: Vec::new(),
                },
            ));
        };
        apply_forced_profile(&mut raw_value, forced_profile)?;
        let (resolved_value, resolution, applied_layers) =
            resolve_composed_config_value_with_explain(&raw_value)?;
        let config = Self::deserialize_resolved_value(resolved_value)?;
        Ok((
            config,
            CompositionExplain {
                resolution,
                applied_layers,
            },
        ))
    }

    /// Save configuration to default location
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be written.
    pub fn save(&self) -> Result<()> {
        let paths = ConfigPaths::default();
        self.save_to_path(&paths.config_file())
    }

    /// Save configuration to the mutable state overlay location.
    ///
    /// # Errors
    ///
    /// Returns an error if the state overlay file cannot be written.
    pub fn save_state_overlay(&self) -> Result<()> {
        let paths = ConfigPaths::default();
        self.save_to_path(&paths.state_config_file())
    }

    /// Save configuration to a specific path
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration file cannot be written.
    pub fn save_to_path(&self, path: &std::path::Path) -> Result<()> {
        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            switchy_fs::sync::create_dir_all(parent)?;
        }

        let contents = bmux_toml::to_string_pretty(self).map_err(|e| ConfigError::ParseError {
            error: e.to_string(),
        })?;

        switchy_fs::sync::write(path, contents)?;
        Ok(())
    }

    /// Validate the configuration
    ///
    /// # Errors
    ///
    /// Returns an error if any configuration values are invalid.
    pub fn validate(&self) -> Result<()> {
        for (field, is_zero) in [
            (
                "general.scrollback_limit",
                self.general.scrollback_limit == 0,
            ),
            ("general.server_timeout", self.general.server_timeout == 0),
            ("recording.segment_mb", self.recording.segment_mb == 0),
            (
                "behavior.mouse.scroll_lines_per_tick",
                self.behavior.mouse.scroll_lines_per_tick == 0,
            ),
            ("recording.export.fps", self.recording.export.fps == 0),
            (
                "recording.export.cursor_blink_period_ms",
                self.recording.export.cursor_blink_period_ms == 0,
            ),
            ("performance.window_ms", self.performance.window_ms == 0),
            (
                "performance.max_events_per_sec",
                self.performance.max_events_per_sec == 0,
            ),
            (
                "performance.max_payload_bytes_per_sec",
                self.performance.max_payload_bytes_per_sec == 0,
            ),
            (
                "behavior.event_coalescing.max_events_per_frame",
                self.behavior.event_coalescing.max_events_per_frame == 0,
            ),
        ] {
            if is_zero {
                return Err(ConfigError::InvalidValue {
                    field: field.to_string(),
                    value: "0".to_string(),
                });
            }
        }

        if let Err(error) = self.keybindings.resolve_timeout() {
            return Err(ConfigError::InvalidValue {
                field: "keybindings".to_string(),
                value: error,
            });
        }

        if let Err(error) = self.keybindings.validate_modes() {
            return Err(ConfigError::InvalidValue {
                field: "keybindings.modes".to_string(),
                value: error,
            });
        }

        if self.recording.export.cursor_bar_width_pct == 0
            || self.recording.export.cursor_bar_width_pct > 100
        {
            return Err(ConfigError::InvalidValue {
                field: "recording.export.cursor_bar_width_pct".to_string(),
                value: self.recording.export.cursor_bar_width_pct.to_string(),
            });
        }
        if self.recording.export.cursor_underline_height_pct == 0
            || self.recording.export.cursor_underline_height_pct > 100
        {
            return Err(ConfigError::InvalidValue {
                field: "recording.export.cursor_underline_height_pct".to_string(),
                value: self
                    .recording
                    .export
                    .cursor_underline_height_pct
                    .to_string(),
            });
        }

        if !(SchedulingConfig::MIN_NICE_ADJUSTMENT..=SchedulingConfig::MAX_NICE_ADJUSTMENT)
            .contains(&self.performance.scheduling.nice_adjustment)
        {
            return Err(ConfigError::InvalidValue {
                field: "performance.scheduling.nice_adjustment".to_string(),
                value: self.performance.scheduling.nice_adjustment.to_string(),
            });
        }

        validate_damage_behavior_config(&self.behavior.damage)?;

        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn sanitize_invalid_values(&mut self) -> Vec<String> {
        let general_defaults = GeneralConfig::default();
        let keybind_defaults = KeyBindingConfig::default();
        let behavior_defaults = BehaviorConfig::default();
        let recording_defaults = RecordingConfig::default();
        let performance_defaults = PerformanceConfig::default();
        let mut repaired_fields = Vec::new();

        if self.general.scrollback_limit == 0 {
            self.general.scrollback_limit = general_defaults.scrollback_limit;
            repaired_fields.push(format!(
                "general.scrollback_limit=0 -> {}",
                general_defaults.scrollback_limit
            ));
        }

        if self.general.server_timeout == 0 {
            self.general.server_timeout = general_defaults.server_timeout;
            repaired_fields.push(format!(
                "general.server_timeout=0 -> {}",
                general_defaults.server_timeout
            ));
        }

        if let Err(error) = self.keybindings.resolve_timeout() {
            self.keybindings.timeout_ms = keybind_defaults.timeout_ms;
            self.keybindings
                .timeout_profile
                .clone_from(&keybind_defaults.timeout_profile);
            self.keybindings.timeout_profiles = keybind_defaults.timeout_profiles;
            repaired_fields.push(format!("keybindings timeout settings -> default ({error})"));
        }

        if self.behavior.mouse == MouseBehaviorConfig::default()
            && self.general.mouse_support != general_defaults.mouse_support
        {
            self.behavior.mouse.enabled = self.general.mouse_support;
            repaired_fields.push(format!(
                "general.mouse_support={} -> behavior.mouse.enabled={}",
                self.general.mouse_support, self.general.mouse_support
            ));
        }

        if self.behavior.mouse.scroll_lines_per_tick == 0 {
            self.behavior.mouse.scroll_lines_per_tick =
                MouseBehaviorConfig::default().scroll_lines_per_tick;
            repaired_fields.push(format!(
                "behavior.mouse.scroll_lines_per_tick=0 -> {}",
                self.behavior.mouse.scroll_lines_per_tick
            ));
        }

        if self.behavior.damage.max_rects == 0 {
            self.behavior.damage.max_rects = behavior_defaults.damage.max_rects;
            repaired_fields.push(format!(
                "behavior.damage.max_rects=0 -> {}",
                self.behavior.damage.max_rects
            ));
        }

        if self.behavior.damage.max_area_percent == 0 || self.behavior.damage.max_area_percent > 100
        {
            self.behavior.damage.max_area_percent = behavior_defaults.damage.max_area_percent;
            repaired_fields.push(format!(
                "behavior.damage.max_area_percent -> {}",
                self.behavior.damage.max_area_percent
            ));
        }

        if self.behavior.event_coalescing.max_events_per_frame == 0 {
            self.behavior.event_coalescing.max_events_per_frame =
                behavior_defaults.event_coalescing.max_events_per_frame;
            repaired_fields.push(format!(
                "behavior.event_coalescing.max_events_per_frame=0 -> {}",
                self.behavior.event_coalescing.max_events_per_frame
            ));
        }

        if self.recording.segment_mb == 0 {
            self.recording.segment_mb = recording_defaults.segment_mb;
            repaired_fields.push(format!(
                "recording.segment_mb=0 -> {}",
                recording_defaults.segment_mb
            ));
        }

        if self.recording.export.fps == 0 {
            self.recording.export.fps = recording_defaults.export.fps;
            repaired_fields.push(format!(
                "recording.export.fps=0 -> {}",
                self.recording.export.fps
            ));
        }

        if self.recording.export.cursor_blink_period_ms == 0 {
            self.recording.export.cursor_blink_period_ms =
                recording_defaults.export.cursor_blink_period_ms;
            repaired_fields.push(format!(
                "recording.export.cursor_blink_period_ms=0 -> {}",
                self.recording.export.cursor_blink_period_ms
            ));
        }
        if self.recording.export.cursor_bar_width_pct == 0
            || self.recording.export.cursor_bar_width_pct > 100
        {
            self.recording.export.cursor_bar_width_pct =
                recording_defaults.export.cursor_bar_width_pct;
            repaired_fields.push(format!(
                "recording.export.cursor_bar_width_pct out of range -> {}",
                self.recording.export.cursor_bar_width_pct
            ));
        }
        if self.recording.export.cursor_underline_height_pct == 0
            || self.recording.export.cursor_underline_height_pct > 100
        {
            self.recording.export.cursor_underline_height_pct =
                recording_defaults.export.cursor_underline_height_pct;
            repaired_fields.push(format!(
                "recording.export.cursor_underline_height_pct out of range -> {}",
                self.recording.export.cursor_underline_height_pct
            ));
        }

        if self.performance.window_ms == 0 {
            self.performance.window_ms = performance_defaults.window_ms;
            repaired_fields.push(format!(
                "performance.window_ms=0 -> {}",
                self.performance.window_ms
            ));
        }

        if self.performance.max_events_per_sec == 0 {
            self.performance.max_events_per_sec = performance_defaults.max_events_per_sec;
            repaired_fields.push(format!(
                "performance.max_events_per_sec=0 -> {}",
                self.performance.max_events_per_sec
            ));
        }

        if self.performance.max_payload_bytes_per_sec == 0 {
            self.performance.max_payload_bytes_per_sec =
                performance_defaults.max_payload_bytes_per_sec;
            repaired_fields.push(format!(
                "performance.max_payload_bytes_per_sec=0 -> {}",
                self.performance.max_payload_bytes_per_sec
            ));
        }

        let clamped_nice = self.performance.scheduling.clamped_nice_adjustment();
        if self.performance.scheduling.nice_adjustment != clamped_nice {
            let original = self.performance.scheduling.nice_adjustment;
            self.performance.scheduling.nice_adjustment = clamped_nice;
            repaired_fields.push(format!(
                "performance.scheduling.nice_adjustment={original} -> {clamped_nice}"
            ));
        }

        repaired_fields
    }

    /// This configuration as `bmux config show` prints it: settings left
    /// unset (whose absence matters, so they are not serialized) show their
    /// default value, as they always have.
    ///
    /// # Errors
    /// Returns an error if the configuration cannot be serialized.
    pub fn display_value(&self) -> Result<bmux_toml::Value> {
        let mut value = bmux_toml::to_value(self).map_err(|error| ConfigError::ParseError {
            error: format!("failed to serialize config: {error}"),
        })?;
        if let Some(bmux_toml::Value::Table(defaults)) = value
            .get_mut("kiosk")
            .and_then(|kiosk| kiosk.get_mut("defaults"))
        {
            defaults
                .entry("enabled".to_string())
                .or_insert(bmux_toml::Value::Boolean(self.kiosk.defaults.enabled));
        }
        if let Some(bmux_toml::Value::Table(web)) = value.get_mut("web") {
            let auth = match self.web.auth {
                WebAuth::None => "none",
                WebAuth::Token => "token",
            };
            web.entry("auth".to_string())
                .or_insert_with(|| bmux_toml::Value::String(auth.to_string()));
        }
        Ok(value)
    }

    /// Merge another configuration into this one
    pub fn merge(&mut self, other: Self) {
        let Ok(mut base) = bmux_toml::to_value(&*self) else {
            *self = other;
            return;
        };
        let Ok(overlay) = bmux_toml::to_value(&other) else {
            *self = other;
            return;
        };
        merge_toml_value(&mut base, overlay);
        if let Ok(merged) = bmux_toml::from_value(base) {
            *self = merged;
        } else {
            *self = other;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AlternateScreenWheelBehavior, BMUX_CONFIG_ENV, BmuxConfig, ConfigLoadOverrides,
        ConfigScopeTarget, MouseBehaviorConfig, MouseClickPropagation,
        MouseSelectionReleaseBehavior, MouseWheelPropagation, ResolvedTimeout,
        SandboxCleanupSource, ScopedConfigLoadRequest, ScrollbackMode, StaleBuildAction,
        push_process_config_overrides,
    };
    use crate::ConfigPaths;
    use crate::test_environment::{EnvVarGuard, env_lock};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path() -> std::path::PathBuf {
        static NEXT_DIRECTORY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = format!(
            "bmux-config-test-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos(),
            NEXT_DIRECTORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = switchy_env::temp_dir().join(unique);
        switchy_fs::sync::create_dir_all(&dir).expect("failed to create temp test directory");
        DIRECTORIES.with_borrow_mut(|directories| directories.0.push(dir.clone()));
        dir.join("bmux.toml")
    }

    thread_local! {
        /// The directories this thread's test made, removed when the thread ends.
        static DIRECTORIES: std::cell::RefCell<Directories> =
            const { std::cell::RefCell::new(Directories(Vec::new())) };
    }

    struct Directories(Vec<std::path::PathBuf>);

    impl Drop for Directories {
        fn drop(&mut self) {
            for directory in self.0.drain(..) {
                // Many tests remove theirs themselves.
                let _ = switchy_fs::sync::remove_dir_all(directory);
            }
        }
    }

    struct CwdGuard {
        previous: std::path::PathBuf,
    }

    impl CwdGuard {
        fn set(path: &std::path::Path) -> Self {
            let previous = std::env::current_dir().expect("current dir");
            std::env::set_current_dir(path).expect("set current dir");
            Self { previous }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.previous).expect("restore current dir");
        }
    }

    #[test]
    fn kiosk_enabled_distinguishes_unset_from_explicit_through_loading() {
        let load = |toml: &str| {
            BmuxConfig::from_resolved_raw_value(bmux_toml::from_str(toml).unwrap())
                .unwrap()
                .kiosk
                .defaults
        };
        let unset = load("");
        assert_eq!(unset.enabled_setting(), None);
        assert!(unset.attach_allowed());
        let enabled = load("[kiosk.defaults]\nenabled = true\n");
        assert_eq!(enabled.enabled_setting(), Some(true));
        assert!(enabled.attach_allowed());
        let disabled = load("[kiosk.defaults]\nenabled = false\n");
        assert_eq!(disabled.enabled_setting(), Some(false));
        assert!(!disabled.attach_allowed());
    }

    #[test]
    fn web_auth_distinguishes_unset_from_explicit_through_loading() {
        let load = |toml: &str| {
            BmuxConfig::from_resolved_raw_value(bmux_toml::from_str(toml).unwrap())
                .unwrap()
                .web
        };
        assert!(!load("").auth_configured());
        assert!(load("[web]\nauth = 'none'\n").auth_configured());
        assert!(load("[web]\nauth = 'token'\n").auth_configured());
    }

    #[test]
    fn config_show_still_prints_unset_kiosk_enabled_and_web_auth_defaults() {
        let value = BmuxConfig::default().display_value().unwrap();
        assert_eq!(
            value
                .get("kiosk")
                .and_then(|kiosk| kiosk.get("defaults"))
                .and_then(|defaults| defaults.get("enabled")),
            Some(&bmux_toml::Value::Boolean(false))
        );
        assert_eq!(
            value.get("web").and_then(|web| web.get("auth")),
            Some(&bmux_toml::Value::String("none".to_string()))
        );
    }

    #[test]
    fn default_config_is_valid() {
        let config = BmuxConfig::default();
        assert!(config.validate().is_ok());
        assert_eq!(config.behavior.stale_build_action, StaleBuildAction::Ignore);
        assert_eq!(config.plugins.enabled, [] as [std::string::String; 0]);
        assert_eq!(config.plugins.disabled, [] as [std::string::String; 0]);
        assert!(config.plugins.routing.required_namespaces.is_empty());
        assert!(config.plugins.routing.required_paths.is_empty());
        assert_eq!(
            config
                .keybindings
                .resolve_timeout()
                .expect("default timeout"),
            ResolvedTimeout::Indefinite
        );
        assert_eq!(config.behavior.mouse.resize_drag_throttle_ms, 32);
    }

    #[test]
    fn retired_native_service_section_is_ignored_like_other_unknown_keys() {
        // The section only configured the removed native v1 service buffers.
        let config: BmuxConfig = bmux_toml::from_str(
            "[plugins.native_service]\ninitial_response_bytes = 0\nmax_response_bytes = 1\n",
        )
        .expect("stale retired section must not break config loading");
        config.validate().expect("retired values are not validated");
    }

    #[test]
    fn retired_diagnostics_max_events_is_ignored_like_other_unknown_keys() {
        // It never did anything; the events file is limited by its size.
        let config: BmuxConfig =
            bmux_toml::from_str("[diagnostics]\nmax_events = 5\npersist = false\n")
                .expect("a retired key must not break config loading");
        assert!(
            !config.diagnostics.persist,
            "the rest of the section counts"
        );
        config.validate().expect("retired values are not validated");
    }

    #[test]
    fn load_missing_file_returns_defaults_without_creating_file() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();

        let config = BmuxConfig::load_from_path(&path).expect("failed loading missing config");
        let defaults = BmuxConfig::default();

        assert!(!switchy_fs::exists(&path));
        assert_eq!(
            config.general.scrollback_limit,
            defaults.general.scrollback_limit
        );
        assert_eq!(
            config.general.server_timeout,
            defaults.general.server_timeout
        );
        assert_eq!(config.keybindings.prefix, defaults.keybindings.prefix);
        assert_eq!(
            config.keybindings.timeout_ms,
            defaults.keybindings.timeout_ms
        );
        assert_eq!(
            config.keybindings.timeout_profile,
            defaults.keybindings.timeout_profile
        );
        assert_eq!(config.plugins.disabled, [] as [std::string::String; 0]);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_plugin_disabled_list() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[plugins]\nenabled = ['bmux.tabs']\ndisabled = ['bmux.permissions']\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.plugins.enabled, vec!["bmux.tabs".to_string()]);
        assert_eq!(
            config.plugins.disabled,
            vec!["bmux.permissions".to_string()]
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_plugin_routing_policy_claims() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[plugins.routing]\nconflict_mode = 'fail_startup'\n[[plugins.routing.required_namespaces]]\nnamespace = 'logs'\nowner = 'third.party.logs'\n[[plugins.routing.required_paths]]\npath = ['playbook','run']\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.plugins.routing.required_namespaces.len(), 1);
        assert_eq!(config.plugins.routing.required_paths.len(), 1);
        assert_eq!(
            config.plugins.routing.required_namespaces[0]
                .owner
                .as_deref(),
            Some("third.party.logs")
        );
        assert_eq!(
            config.plugins.routing.required_paths[0].path,
            vec!["playbook".to_string(), "run".to_string()]
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_connection_targets_and_refuses_removed_transports() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            "[connections]\ndefault_target = 'here'\n[connections.targets.here]\ntransport = 'local'\n[connections.targets.prod]\ntransport = 'ssh'\nhost = 'prod.example.com'\nport = 2222\n",
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.connections.default_target.as_deref(), Some("here"));
        let target = |name: &str| {
            config
                .connections
                .targets
                .get(name)
                .expect("target missing")
                .transport
        };
        assert_eq!(target("here"), crate::ConnectionTransport::Local);
        // A removed transport still loads, so the rest of the config works, but it is
        // never mistaken for the local server.
        assert_eq!(target("prod"), crate::ConnectionTransport::Unsupported);
    }

    #[test]
    fn composition_active_profile_applies_full_config_patch() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "dev"
layer_order = ["defaults", "config", "profile:active"]

[composition.profiles.dev.patch.general]
server_timeout = 7777

[composition.profiles.dev.patch.behavior]
pane_term = "xterm-256color"
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.general.server_timeout, 7777);
        assert_eq!(config.behavior.pane_term, "xterm-256color");
    }

    #[test]
    fn composition_multiple_parent_rightmost_wins() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "child"

[composition.profiles.left.patch.general]
server_timeout = 100

[composition.profiles.right.patch.general]
server_timeout = 200

[composition.profiles.child]
extends = ["left", "right"]
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.general.server_timeout, 200);
    }

    #[test]
    fn composition_built_in_vim_profile_loads_file_backed_modes() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "vim"
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config
                .keybindings
                .modes
                .get("normal")
                .and_then(|mode| mode.bindings.get(":")),
            Some(&"enter_mode command".to_string())
        );
        let insert_bindings = &config
            .keybindings
            .modes
            .get("insert")
            .expect("insert mode should exist")
            .bindings;
        assert_eq!(
            insert_bindings.get("ctrl+a escape"),
            Some(&"enter_mode normal".to_string())
        );
        assert!(!insert_bindings.contains_key("ctrl+c"));
        assert!(!insert_bindings.contains_key("escape"));
        assert!(config.keybindings.modes.contains_key("visual"));
        assert!(config.keybindings.modes.contains_key("command"));
    }

    #[test]
    fn composition_user_profile_can_extend_built_in_profiles() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "team"

[composition.profiles.team]
extends = ["zellij_compat", "tmux_compat"]
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.keybindings.initial_mode, "insert");
        assert_eq!(config.keybindings.prefix, "ctrl+b");
        assert_eq!(
            config.keybindings.runtime.get("n"),
            Some(&"plugin:bmux.tabs:next-tab".to_string())
        );
        assert_eq!(
            config.keybindings.global.get("alt+n"),
            Some(&"split_focused_horizontal".to_string())
        );
    }

    #[test]
    fn built_in_profiles_search_and_move_in_scroll_mode() {
        for profile in ["tmux_compat", "zellij_compat"] {
            let path = temp_config_path();
            let text = format!("[composition]\nactive_profile = \"{profile}\"\n");
            switchy_fs::sync::write(&path, text).expect("write temp config");
            let bindings = BmuxConfig::load_from_path(&path)
                .expect("failed loading config")
                .keybindings;
            let enter = if profile == "tmux_compat" {
                bindings.runtime.get("[")
            } else {
                bindings.global.get("ctrl+s")
            };
            assert_eq!(enter.map(String::as_str), Some("enter_scroll_mode"));
            for (key, action) in [
                ("/", "search_forward"),
                ("?", "search_backward"),
                ("n", "search_next"),
                ("shift+n", "search_previous"),
                ("w", "move_cursor_next_word"),
                ("b", "move_cursor_previous_word"),
                ("e", "move_cursor_word_end"),
                ("0", "move_cursor_line_start"),
                ("$", "move_cursor_line_end"),
                ("ctrl+u", "scroll_up_half_page"),
                ("ctrl+d", "scroll_down_half_page"),
                ("shift+v", "begin_line_selection"),
                ("ctrl+v", "begin_block_selection"),
            ] {
                let bound = bindings.scroll.get(key).map(String::as_str);
                assert_eq!(bound, Some(action), "{key} in {profile}");
            }
        }
    }

    #[test]
    fn composition_built_in_zellij_uses_passthrough_defaults() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "zellij_compat"
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.keybindings.initial_mode, "insert");
        assert!(
            config
                .keybindings
                .modes
                .get("insert")
                .is_some_and(|mode| mode.passthrough)
        );
        assert!(!config.keybindings.modes.contains_key("visual"));
        assert!(!config.keybindings.modes.contains_key("command"));
        let insert_bindings = &config
            .keybindings
            .modes
            .get("insert")
            .expect("insert mode should exist")
            .bindings;
        assert_eq!(config.keybindings.prefix, "");
        assert!(insert_bindings.keys().all(|key| !key.starts_with("ctrl+a")));
        assert_eq!(
            insert_bindings.get("ctrl+p h"),
            Some(&"focus_left_pane".to_string())
        );
        assert_eq!(
            insert_bindings.get("ctrl+p w"),
            Some(&"plugin:bmux.tabs:toggle-floating-panes".to_string())
        );
        assert_eq!(
            insert_bindings.get("ctrl+t n"),
            Some(&"plugin:bmux.tabs:new-tab".to_string())
        );
        assert_eq!(
            insert_bindings.get("ctrl+n plus"),
            Some(&"increase_split".to_string())
        );
        assert_eq!(
            config.keybindings.global.get("ctrl+s"),
            Some(&"enter_scroll_mode".to_string())
        );
        assert_eq!(
            config.keybindings.global.get("alt+n"),
            Some(&"split_focused_horizontal".to_string())
        );
        assert!(!config.keybindings.global.contains_key("alt+v"));
        assert!(!config.keybindings.global.contains_key("alt+x"));
        assert!(!config.keybindings.global.contains_key("alt+z"));
    }

    #[test]
    fn composition_layer_order_is_configurable() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "dev"
layer_order = ["defaults", "config", "profile:active"]

[general]
server_timeout = 200

[composition.profiles.dev.patch.general]
server_timeout = 900
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.general.server_timeout, 900);
    }

    #[test]
    fn composition_rejects_inheritance_cycles() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "a"

[composition.profiles.a]
extends = ["b"]

[composition.profiles.b]
extends = ["a"]
"#,
        )
        .expect("write temp config");

        let error = BmuxConfig::load_from_path(&path).expect_err("cycle should fail");
        match error {
            super::ConfigError::InvalidValue { field, value } => {
                assert_eq!(field, "composition.profiles");
                assert!(value.contains("cycle"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn composition_arrays_replace_instead_of_append() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "dev"
layer_order = ["defaults", "config", "profile:active"]

[plugins]
enabled = ["one", "two"]

[composition.profiles.dev.patch.plugins]
enabled = ["three"]
"#,
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.plugins.enabled, vec!["three".to_string()]);
    }

    #[test]
    fn composition_auto_select_uses_first_matching_rule() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            format!(
                r#"
[composition]
layer_order = ["defaults", "profile:active", "config"]

[[composition.auto_select]]
profile = "first"
os = "{os}"

[[composition.auto_select]]
profile = "second"
os = "{os}"

[composition.profiles.first.patch.general]
server_timeout = 111

[composition.profiles.second.patch.general]
server_timeout = 222
"#,
                os = std::env::consts::OS
            ),
        )
        .expect("write temp config");

        let (config, resolution) =
            BmuxConfig::load_from_path_with_resolution(&path, None).expect("failed loading config");
        assert_eq!(config.general.server_timeout, 111);
        assert_eq!(resolution.selected_profile, Some("first".to_string()));
        assert_eq!(resolution.matched_auto_select_index, Some(0));
    }

    #[test]
    fn composition_forced_profile_overrides_auto_select() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
layer_order = ["defaults", "profile:active", "config"]

[[composition.auto_select]]
profile = "first"
os = "macos"

[composition.profiles.first.patch.general]
server_timeout = 111

[composition.profiles.second.patch.general]
server_timeout = 222
"#,
        )
        .expect("write temp config");

        let (config, resolution) =
            BmuxConfig::load_from_path_with_resolution(&path, Some("second"))
                .expect("failed loading config");
        assert_eq!(config.general.server_timeout, 222);
        assert_eq!(resolution.selected_profile, Some("second".to_string()));
        assert_eq!(
            resolution.selected_profile_source,
            Some("composition.active_profile".to_string())
        );
    }

    #[test]
    fn composition_explain_reports_changed_paths_per_layer() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            r#"
[composition]
active_profile = "tmux_compat"

[general]
server_timeout = 1234
"#,
        )
        .expect("write temp config");

        let (_config, explain) =
            BmuxConfig::load_from_path_with_explain(&path, None).expect("failed loading config");
        assert_eq!(
            explain.resolution.selected_profile.as_deref(),
            Some("tmux_compat")
        );
        let profile_layer = explain
            .applied_layers
            .iter()
            .find(|layer| layer.layer == "profile:active")
            .expect("profile layer should exist");
        assert!(
            profile_layer
                .changed_paths
                .iter()
                .any(|path| path == "keybindings.prefix")
        );
        let config_layer = explain
            .applied_layers
            .iter()
            .find(|layer| layer.layer == "config")
            .expect("config layer should exist");
        assert!(
            config_layer
                .changed_paths
                .iter()
                .any(|path| path == "general.server_timeout")
        );
    }

    #[test]
    fn load_expands_plugin_search_paths() {
        let Some(home) = switchy::fs::directories::home_dir() else {
            return;
        };

        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[plugins]\nsearch_paths = ['$HOME/.local/share/bmux/plugins', '~/bmux/plugins']\n",
        )
        .expect("write temp config");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.plugins.search_paths,
            vec![
                home.join(".local")
                    .join("share")
                    .join("bmux")
                    .join("plugins"),
                home.join("bmux").join("plugins"),
            ]
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn bracketed_paste_behavior_defaults_enabled_and_parses_explicit_values() {
        let omitted: BmuxConfig = bmux_toml::from_str("").expect("default config should parse");
        assert!(omitted.behavior.bracketed_paste);

        let enabled: BmuxConfig = bmux_toml::from_str("[behavior]\nbracketed_paste = true\n")
            .expect("enabled bracketed paste should parse");
        assert!(enabled.behavior.bracketed_paste);

        let disabled: BmuxConfig = bmux_toml::from_str("[behavior]\nbracketed_paste = false\n")
            .expect("disabled bracketed paste should parse");
        assert!(!disabled.behavior.bracketed_paste);
    }

    #[test]
    fn redact_patterns_default_empty_and_parse_as_a_list() {
        let omitted: BmuxConfig = bmux_toml::from_str("").expect("default config should parse");
        assert_eq!(omitted.behavior.redact_patterns, Vec::<String>::new());

        let set: BmuxConfig = bmux_toml::from_str(
            "[behavior]\nredact_patterns = ['AKIA[0-9A-Z]{16}', 'token=\\S+']\n",
        )
        .expect("redact patterns should parse");
        assert_eq!(
            set.behavior.redact_patterns,
            vec!["AKIA[0-9A-Z]{16}".to_string(), "token=\\S+".to_string()]
        );
    }

    #[test]
    fn load_repairs_zero_general_limits_without_persisting() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();

        switchy_fs::sync::write(
            &path,
            "[general]\nscrollback_limit = 0\nserver_timeout = 0\n",
        )
        .expect("failed writing invalid config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.general.scrollback_limit, 10_000);
        assert_eq!(config.general.server_timeout, 5_000);

        let persisted =
            switchy_fs::sync::read_to_string(&path).expect("failed reading config file");
        assert!(persisted.contains("scrollback_limit = 0"));
        assert!(persisted.contains("server_timeout = 0"));

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_repairs_invalid_fields_and_keeps_valid_behavior_settings_without_persisting() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();

        switchy_fs::sync::write(
            &path,
            r#"[general]
scrollback_limit = 0
server_timeout = 5000

[behavior]
pane_term = "xterm-256color"

[behavior.damage]
max_rects = 0
max_area_percent = 101

[behavior.event_coalescing]
max_events_per_frame = 0

[keybindings]
prefix = ""
timeout_profile = "warp"

[keybindings.timeout_profiles]
fast = 10
"#,
        )
        .expect("failed writing invalid config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.general.scrollback_limit, 10_000);
        assert_eq!(config.general.server_timeout, 5_000);
        assert_eq!(config.keybindings.prefix, "");
        assert_eq!(
            config
                .keybindings
                .resolve_timeout()
                .expect("resolved timeout"),
            ResolvedTimeout::Indefinite
        );
        assert_eq!(config.behavior.pane_term, "xterm-256color");
        assert_eq!(config.behavior.damage.max_rects, 64);
        assert_eq!(config.behavior.damage.max_area_percent, 60);
        assert_eq!(config.behavior.event_coalescing.max_events_per_frame, 64);

        let persisted =
            switchy_fs::sync::read_to_string(&path).expect("failed reading config file");
        assert!(persisted.contains("scrollback_limit = 0"));
        assert!(persisted.contains("prefix = \"\""));
        assert!(persisted.contains("timeout_profile = \"warp\""));
        assert!(persisted.contains("fast = 10"));
        assert!(persisted.contains("max_rects = 0"));
        assert!(persisted.contains("max_area_percent = 101"));
        assert!(persisted.contains("max_events_per_frame = 0"));
        assert!(persisted.contains("pane_term = \"xterm-256color\""));

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn timeout_profile_resolves_with_override() {
        let mut config = BmuxConfig::default();
        config.keybindings.timeout_profile = Some("traditional".to_string());
        config
            .keybindings
            .timeout_profiles
            .insert("traditional".to_string(), 450);

        assert_eq!(
            config
                .keybindings
                .resolve_timeout()
                .expect("resolved timeout"),
            ResolvedTimeout::Profile {
                name: "traditional".to_string(),
                ms: 450,
            }
        );
    }

    #[test]
    fn exact_timeout_takes_precedence_over_profile() {
        let mut config = BmuxConfig::default();
        config.keybindings.timeout_ms = Some(275);
        config.keybindings.timeout_profile = Some("slow".to_string());

        assert_eq!(
            config
                .keybindings
                .resolve_timeout()
                .expect("resolved timeout"),
            ResolvedTimeout::Exact(275)
        );
    }

    #[test]
    fn invalid_profile_repairs_to_indefinite_without_persisting() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            r#"[keybindings]
timeout_profile = "missing"
"#,
        )
        .expect("failed writing invalid config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config
                .keybindings
                .resolve_timeout()
                .expect("resolved timeout"),
            ResolvedTimeout::Indefinite
        );
        assert_eq!(config.keybindings.timeout_profile, None);

        let persisted =
            switchy_fs::sync::read_to_string(&path).expect("failed reading config file");
        assert!(persisted.contains("timeout_profile = \"missing\""));

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_warn_stale_build_action() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\nstale_build_action = \"warn\"\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.behavior.stale_build_action, StaleBuildAction::Warn);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_ignore_stale_build_action() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\nstale_build_action = \"ignore\"\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.behavior.stale_build_action, StaleBuildAction::Ignore);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn attach_mouse_config_maps_legacy_general_mouse_support_when_mouse_block_uses_defaults() {
        let mut config = BmuxConfig::default();
        config.general.mouse_support = false;

        let mouse = config.attach_mouse_config();
        assert!(!mouse.enabled);
    }

    #[test]
    fn load_preserves_zero_hover_delay_and_repairs_invalid_mouse_values_without_persisting() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[behavior.mouse]\nhover_delay_ms = 0\nscroll_lines_per_tick = 0\n",
        )
        .expect("failed writing invalid config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.behavior.mouse.hover_delay_ms, 0);
        assert_eq!(config.behavior.mouse.scroll_lines_per_tick, 3);

        let persisted =
            switchy_fs::sync::read_to_string(&path).expect("failed reading config file");
        assert!(persisted.contains("hover_delay_ms = 0"));
        assert!(persisted.contains("scroll_lines_per_tick = 0"));

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn mouse_defaults_use_terminal_like_scrollback_behavior() {
        let mouse = BmuxConfig::default().behavior.mouse;
        assert_eq!(
            mouse.click_propagation,
            MouseClickPropagation::FocusAndForward
        );
        assert_eq!(mouse.wheel_propagation, MouseWheelPropagation::Auto);
        assert_eq!(
            mouse.alternate_screen_wheel,
            AlternateScreenWheelBehavior::CursorKeys
        );
        assert_eq!(mouse.selection_release, MouseSelectionReleaseBehavior::Auto);
        assert!(mouse.resize_borders);
        assert_eq!(mouse.hover_delay_ms, 0);
    }

    #[test]
    fn pointer_shapes_default_enabled_and_round_trip_independently_of_capture() {
        assert!(MouseBehaviorConfig::default().pointer_shapes);
        let mouse: MouseBehaviorConfig =
            bmux_toml::from_str("enabled = false\n").expect("legacy mouse config");
        assert!(mouse.pointer_shapes);
        assert!(!mouse.enabled);
        let disabled: MouseBehaviorConfig =
            bmux_toml::from_str("pointer_shapes = false\n").expect("pointer shapes config");
        assert!(!disabled.pointer_shapes);
        assert!(disabled.enabled);
        let encoded = bmux_toml::to_string(&disabled).expect("serialize mouse config");
        let restored: MouseBehaviorConfig =
            bmux_toml::from_str(&encoded).expect("restore mouse config");
        assert_eq!(restored, disabled);
    }

    #[test]
    fn load_parses_mouse_resize_borders_toggle() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior.mouse]\nresize_borders = false\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert!(!config.behavior.mouse.resize_borders);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_parses_mouse_propagation_modes() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[behavior.mouse]\nclick_propagation = \"forward_only\"\nwheel_propagation = \"forward_and_scrollback\"\nalternate_screen_wheel = \"scrollback_only\"\nselection_release = \"copy_and_exit\"\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.behavior.mouse.click_propagation,
            MouseClickPropagation::ForwardOnly
        );
        assert_eq!(
            config.behavior.mouse.wheel_propagation,
            MouseWheelPropagation::ForwardAndScrollback
        );
        assert_eq!(
            config.behavior.mouse.alternate_screen_wheel,
            AlternateScreenWheelBehavior::ScrollbackOnly
        );
        assert_eq!(
            config.behavior.mouse.selection_release,
            MouseSelectionReleaseBehavior::CopyAndExit
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn effective_mouse_propagation_honors_legacy_flags() {
        let mut config = BmuxConfig::default();
        config.behavior.mouse.focus_on_click = false;
        config.behavior.mouse.wheel_propagation = MouseWheelPropagation::ForwardAndScrollback;
        config.behavior.mouse.scroll_scrollback = false;

        assert_eq!(
            config.behavior.mouse.effective_click_propagation(),
            MouseClickPropagation::ForwardOnly
        );
        assert_eq!(
            config.behavior.mouse.effective_wheel_propagation(),
            MouseWheelPropagation::ForwardOnly
        );
    }

    #[test]
    fn recordings_dir_uses_default_when_unset() {
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/config"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let config = BmuxConfig::default();

        assert_eq!(config.recordings_dir(&paths), paths.recordings_dir());
    }

    #[test]
    fn recordings_dir_uses_absolute_override() {
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/config"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let mut config = BmuxConfig::default();
        config.recording.dir = Some(std::path::PathBuf::from("/custom/recordings"));

        assert_eq!(
            config.recordings_dir(&paths),
            std::path::PathBuf::from("/custom/recordings")
        );
    }

    #[test]
    fn recordings_dir_resolves_relative_to_config_file_directory() {
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/cfg-root"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let mut config = BmuxConfig::default();
        config.recording.dir = Some(std::path::PathBuf::from("recordings/custom"));

        assert_eq!(
            config.recordings_dir(&paths),
            std::path::PathBuf::from("/cfg-root/recordings/custom")
        );
    }

    #[test]
    fn load_parses_recording_dir_override() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[recording]\ndir = 'recordings/custom'\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.recording.dir,
            Some(std::path::PathBuf::from("recordings/custom"))
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_expands_recording_path_fields() {
        let Some(home) = switchy::fs::directories::home_dir() else {
            return;
        };

        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[recording]\ndir = '~/bmux-recordings'\nauto_export = true\nauto_export_dir = '${HOME}/bmux-gifs'\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.recording.dir, Some(home.join("bmux-recordings")));
        assert_eq!(
            config.recording.auto_export_dir,
            Some(home.join("bmux-gifs"))
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn interpolate_path_tokens_keeps_unresolved_vars_literal_and_reports_warning() {
        let mut suffix = 0usize;
        let missing = loop {
            let candidate = format!("BMUX_CONFIG_TEST_MISSING_{}_{}", std::process::id(), suffix);
            if switchy_env::var_os(&candidate).is_none() {
                break candidate;
            }
            suffix += 1;
        };
        let raw = format!("${missing}/dir");
        let (expanded, warnings) =
            BmuxConfig::interpolate_path_tokens(std::path::Path::new(&raw), "recording.dir");

        assert_eq!(expanded, std::path::PathBuf::from(raw));
        assert!(warnings.iter().any(|warning| warning.contains(&missing)));
    }

    #[test]
    fn interpolate_path_tokens_supports_escaped_dollar() {
        let (expanded, warnings) =
            BmuxConfig::interpolate_path_tokens(std::path::Path::new("$$HOME/cache"), "field");

        assert_eq!(expanded, std::path::PathBuf::from("$HOME/cache"));
        assert_eq!(warnings, [] as [std::string::String; 0]);
    }

    #[test]
    fn recording_auto_export_defaults_disabled_without_custom_dir() {
        let config = BmuxConfig::default();
        assert!(!config.recording.auto_export);
        assert!(config.recording.auto_export_dir.is_none());
    }

    #[test]
    fn recording_auto_export_dir_uses_absolute_override() {
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/config"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let mut config = BmuxConfig::default();
        config.recording.auto_export_dir = Some(std::path::PathBuf::from("/exports/gif"));

        assert_eq!(
            config.recording_auto_export_dir(&paths),
            Some(std::path::PathBuf::from("/exports/gif"))
        );
    }

    #[test]
    fn recording_auto_export_dir_resolves_relative_to_config_file_directory() {
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/cfg-root"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let mut config = BmuxConfig::default();
        config.recording.auto_export_dir = Some(std::path::PathBuf::from("exports/gif"));

        assert_eq!(
            config.recording_auto_export_dir(&paths),
            Some(std::path::PathBuf::from("/cfg-root/exports/gif"))
        );
    }

    #[test]
    fn load_parses_recording_auto_export_settings() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[recording]\nauto_export = true\nauto_export_dir = 'exports/gif'\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert!(config.recording.auto_export);
        assert_eq!(
            config.recording.auto_export_dir,
            Some(std::path::PathBuf::from("exports/gif"))
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn sandbox_cleanup_defaults_are_stable() {
        let config = BmuxConfig::default();
        assert!(!config.sandbox.cleanup.failed_only);
        assert_eq!(config.sandbox.cleanup.older_than_secs, 300);
        assert_eq!(config.sandbox.cleanup.source, SandboxCleanupSource::All);
    }

    #[test]
    fn load_parses_sandbox_cleanup_defaults() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[sandbox.cleanup]\nfailed_only = true\nolder_than_secs = 42\nsource = 'playbook'\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert!(config.sandbox.cleanup.failed_only);
        assert_eq!(config.sandbox.cleanup.older_than_secs, 42);
        assert_eq!(
            config.sandbox.cleanup.source,
            SandboxCleanupSource::Playbook
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn recording_export_defaults_include_cursor_settings() {
        let config = BmuxConfig::default();
        assert_eq!(
            config.recording.export.fps,
            crate::DEFAULT_RECORDING_EXPORT_FPS
        );
        assert_eq!(
            config.recording.export.cursor,
            crate::RecordingExportCursorMode::Auto
        );
        assert_eq!(
            config.recording.export.cursor_shape,
            crate::RecordingExportCursorShape::Auto
        );
        assert_eq!(
            config.recording.export.cursor_blink,
            crate::RecordingExportCursorBlinkMode::Auto
        );
        assert_eq!(config.recording.export.cursor_blink_period_ms, 500);
        assert_eq!(config.recording.export.cursor_color, "auto");
        assert_eq!(
            config.recording.export.cursor_profile,
            crate::RecordingExportCursorProfile::Auto
        );
        assert_eq!(config.recording.export.cursor_solid_after_activity_ms, None);
        assert_eq!(config.recording.export.cursor_solid_after_input_ms, None);
        assert_eq!(config.recording.export.cursor_solid_after_output_ms, None);
        assert_eq!(config.recording.export.cursor_solid_after_cursor_ms, None);
        assert_eq!(
            config.recording.export.cursor_paint_mode,
            crate::RecordingExportCursorPaintMode::Auto
        );
        assert_eq!(
            config.recording.export.cursor_text_mode,
            crate::RecordingExportCursorTextMode::Auto
        );
        assert_eq!(config.recording.export.cursor_bar_width_pct, 16);
        assert_eq!(config.recording.export.cursor_underline_height_pct, 12);
        assert_eq!(
            config.recording.export.palette_source,
            crate::RecordingExportPaletteSource::Auto
        );
        assert_eq!(config.recording.export.palette_foreground, None);
        assert_eq!(config.recording.export.palette_background, None);
        assert_eq!(
            config.recording.export.palette_colors,
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn load_parses_recording_export_cursor_defaults() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(
            &path,
            "[recording.export]\nfps = 30\ncursor = 'on'\ncursor_shape = 'underline'\ncursor_blink = 'off'\ncursor_blink_period_ms = 650\ncursor_color = '#44aaee'\ncursor_profile = 'ghostty'\ncursor_solid_after_activity_ms = 900\ncursor_solid_after_input_ms = 910\ncursor_solid_after_output_ms = 920\ncursor_solid_after_cursor_ms = 930\ncursor_paint_mode = 'fill'\ncursor_text_mode = 'swap_fg_bg'\ncursor_bar_width_pct = 14\ncursor_underline_height_pct = 11\npalette_source = 'recording'\npalette_foreground = '#d0d0d0'\npalette_background = '#101010'\npalette_colors = ['5=#bb78d9', '9=#ff6655']\n",
        )
        .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(config.recording.export.fps, 30);
        assert_eq!(
            config.recording.export.cursor,
            crate::RecordingExportCursorMode::On
        );
        assert_eq!(
            config.recording.export.cursor_shape,
            crate::RecordingExportCursorShape::Underline
        );
        assert_eq!(
            config.recording.export.cursor_blink,
            crate::RecordingExportCursorBlinkMode::Off
        );
        assert_eq!(config.recording.export.cursor_blink_period_ms, 650);
        assert_eq!(config.recording.export.cursor_color, "#44aaee");
        assert_eq!(
            config.recording.export.cursor_profile,
            crate::RecordingExportCursorProfile::Ghostty
        );
        assert_eq!(
            config.recording.export.cursor_solid_after_activity_ms,
            Some(900)
        );
        assert_eq!(
            config.recording.export.cursor_solid_after_input_ms,
            Some(910)
        );
        assert_eq!(
            config.recording.export.cursor_solid_after_output_ms,
            Some(920)
        );
        assert_eq!(
            config.recording.export.cursor_solid_after_cursor_ms,
            Some(930)
        );
        assert_eq!(
            config.recording.export.cursor_paint_mode,
            crate::RecordingExportCursorPaintMode::Fill
        );
        assert_eq!(
            config.recording.export.cursor_text_mode,
            crate::RecordingExportCursorTextMode::SwapFgBg
        );
        assert_eq!(config.recording.export.cursor_bar_width_pct, 14);
        assert_eq!(config.recording.export.cursor_underline_height_pct, 11);
        assert_eq!(
            config.recording.export.palette_source,
            crate::RecordingExportPaletteSource::Recording
        );
        assert_eq!(
            config.recording.export.palette_foreground,
            Some("#d0d0d0".to_string())
        );
        assert_eq!(
            config.recording.export.palette_background,
            Some("#101010".to_string())
        );
        assert_eq!(
            config.recording.export.palette_colors,
            vec!["5=#bb78d9".to_string(), "9=#ff6655".to_string()]
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn pane_restore_method_default_is_snapshot() {
        let config = BmuxConfig::default();
        assert_eq!(
            config.behavior.pane_restore_method,
            crate::PaneRestoreMethod::Snapshot
        );
    }

    #[test]
    fn pane_shell_integration_default_is_enabled() {
        let config = BmuxConfig::default();
        assert!(config.behavior.pane_shell_integration);
    }

    #[test]
    fn pane_shell_integration_deserializes_false() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\npane_shell_integration = false\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert!(!config.behavior.pane_shell_integration);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn pane_shell_integration_defaults_when_missing_from_config() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\nexit_empty = true\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert!(config.behavior.pane_shell_integration);

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn pane_restore_method_deserializes_snapshot() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\npane_restore_method = \"snapshot\"\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.behavior.pane_restore_method,
            crate::PaneRestoreMethod::Snapshot
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn pane_restore_method_deserializes_retain() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\npane_restore_method = \"retain\"\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.behavior.pane_restore_method,
            crate::PaneRestoreMethod::Retain
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn pane_restore_method_defaults_when_missing_from_config() {
        let path = temp_config_path();
        let dir = path.parent().expect("temp dir").to_path_buf();
        switchy_fs::sync::write(&path, "[behavior]\nexit_empty = true\n")
            .expect("failed writing config fixture");

        let config = BmuxConfig::load_from_path(&path).expect("failed loading config");
        assert_eq!(
            config.behavior.pane_restore_method,
            crate::PaneRestoreMethod::Snapshot
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("failed cleaning temp test directory");
    }

    #[test]
    fn load_merges_discovered_env_and_cli_config_layers_in_precedence_order() {
        let _guard = env_lock().lock().expect("env lock");
        let base_path = temp_config_path();
        let dir = base_path.parent().expect("temp dir").to_path_buf();
        let env_path = dir.join("env-layer.toml");
        let cli_path = dir.join("cli-layer.toml");
        switchy_fs::sync::write(
            &base_path,
            "[general]\nserver_timeout = 100\n[keybindings.global]\n\"alt+1\" = \"focus_left_pane\"\n",
        )
        .expect("write base config");
        switchy_fs::sync::write(&env_path, "[general]\nserver_timeout = 200\n")
            .expect("write env config");
        switchy_fs::sync::write(
            &cli_path,
            "[general]\nserver_timeout = 300\n[keybindings.global]\n\"alt+2\" = \"focus_right_pane\"\n",
        )
        .expect("write cli config");

        let _config_dir_guard =
            EnvVarGuard::set("BMUX_CONFIG_DIR", dir.to_str().expect("temp dir utf-8"));
        let _env_guard = EnvVarGuard::set(BMUX_CONFIG_ENV, env_path.to_str().expect("env utf-8"));
        let _override_guard = push_process_config_overrides(ConfigLoadOverrides {
            base_config_path: None,
            env_config_path: Some(env_path),
            env_config_toml: None,
            cli_config_path: Some(cli_path),
        });

        let config = BmuxConfig::load().expect("load merged config");
        assert_eq!(config.general.server_timeout, 300);
        assert_eq!(
            config.keybindings.global.get("alt+1"),
            Some(&"focus_left_pane".to_string())
        );
        assert_eq!(
            config.keybindings.global.get("alt+2"),
            Some(&"focus_right_pane".to_string())
        );

        switchy_fs::sync::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    #[test]
    fn load_resolves_relative_env_and_cli_config_paths_from_cwd() {
        let _guard = env_lock().lock().expect("env lock");
        let dir = temp_config_path().parent().expect("temp dir").to_path_buf();
        // The working directory is a real one in a simulator build as well.
        std::fs::create_dir_all(&dir).expect("real directory");
        let cwd_guard = CwdGuard::set(&dir);
        let real = std::env::current_dir().expect("current dir");
        switchy_fs::sync::create_dir_all(&real).expect("the same directory for the files");
        let base_path = real.join("bmux.toml");
        let env_path = real.join("relative-env.toml");
        let cli_path = real.join("relative-cli.toml");
        switchy_fs::sync::write(&base_path, "[general]\nserver_timeout = 100\n")
            .expect("write base");
        switchy_fs::sync::write(&env_path, "[general]\nserver_timeout = 150\n").expect("write env");
        switchy_fs::sync::write(&cli_path, "[general]\nserver_timeout = 175\n").expect("write cli");

        let _config_dir_guard = EnvVarGuard::set("BMUX_CONFIG_DIR", ".");
        let _override_guard = push_process_config_overrides(ConfigLoadOverrides {
            base_config_path: None,
            env_config_path: Some(std::path::PathBuf::from("relative-env.toml")),
            env_config_toml: None,
            cli_config_path: Some(std::path::PathBuf::from("relative-cli.toml")),
        });

        let config = BmuxConfig::load().expect("load merged config");
        assert_eq!(config.general.server_timeout, 175);

        // Windows cannot remove the current directory.
        drop(cwd_guard);
        switchy_fs::sync::remove_dir_all(&real).expect("cleanup temp dir");
        let _ = std::fs::remove_dir_all(&real);
    }

    #[test]
    fn load_fails_when_config_override_path_is_missing() {
        let _guard = env_lock().lock().expect("env lock");
        let _config_dir_guard = EnvVarGuard::unset("BMUX_CONFIG_DIR");
        let missing = switchy_env::temp_dir().join(format!(
            "bmux-missing-config-override-{}-{}.toml",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        let _env_guard = EnvVarGuard::unset(BMUX_CONFIG_ENV);
        let _override_guard = push_process_config_overrides(ConfigLoadOverrides {
            base_config_path: None,
            env_config_path: Some(missing),
            env_config_toml: None,
            cli_config_path: None,
        });

        let error = BmuxConfig::load().expect_err("missing override should fail");
        assert!(matches!(error, crate::ConfigError::FileNotFound { .. }));
    }

    #[test]
    fn base_config_is_merged_below_primary() {
        let _guard = env_lock().lock().expect("env lock");
        let _config_dir_guard = EnvVarGuard::unset("BMUX_CONFIG_DIR");
        let _env_guard = EnvVarGuard::unset(BMUX_CONFIG_ENV);
        let _no_base_guard = EnvVarGuard::unset("BMUX_NO_BASE_CONFIG");

        let dir = switchy_env::temp_dir().join(format!(
            "bmux-base-layer-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        switchy_fs::sync::create_dir_all(&dir).expect("mkdir");

        let base_path = dir.join("base.toml");
        switchy_fs::sync::write(
            &base_path,
            "[general]\nserver_timeout = 999\nscrollback_limit = 555\n",
        )
        .expect("write base");

        let primary_path = dir.join("bmux.toml");
        switchy_fs::sync::write(&primary_path, "[general]\nscrollback_limit = 1234\n")
            .expect("write primary");

        // Use the "explicit overrides" path: pass a non-empty overrides set
        // with base + primary, and verify primary wins for shared keys while
        // base provides keys the primary does not set.
        let overrides = ConfigLoadOverrides {
            base_config_path: Some(base_path),
            env_config_path: None,
            env_config_toml: None,
            cli_config_path: None,
        };
        let config = BmuxConfig::load_from_path_with_overrides(&primary_path, &overrides)
            .expect("load with base");
        // Base-only key survives.
        assert_eq!(config.general.server_timeout, 999);
        // Primary-set key wins.
        assert_eq!(config.general.scrollback_limit, 1234);

        // With BMUX_NO_BASE_CONFIG, base is dropped entirely → server_timeout
        // returns to its default.
        let _no_base = EnvVarGuard::set("BMUX_NO_BASE_CONFIG", "1");
        let config_no_base = BmuxConfig::load_from_path_with_overrides(&primary_path, &overrides)
            .expect("load without base");
        assert_ne!(config_no_base.general.server_timeout, 999);

        switchy_fs::sync::remove_dir_all(&dir).ok();
    }

    #[test]
    fn removed_status_position_is_rejected_with_plugin_migration() {
        let path = temp_config_path();
        switchy_fs::sync::write(&path, "[appearance]\nstatus_position = 'TOP'\n")
            .expect("write removed setting");

        let error = BmuxConfig::load_from_path(&path).expect_err("removed setting must fail");
        let message = error.to_string();
        assert!(message.contains("appearance.status_position"));
        assert!(message.contains("bmux.tab_bar"));
        switchy_fs::sync::remove_dir_all(path.parent().expect("config parent")).ok();
    }

    #[test]
    fn removed_scoped_status_position_is_rejected_with_plugin_migration() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            "[bmux.scopes.pane.config.appearance]\nstatus_position = 'TOP'\n",
        )
        .expect("write removed scoped setting");

        let request = ScopedConfigLoadRequest::new(ConfigScopeTarget::new("pane"));
        let error = BmuxConfig::load_from_path_for_scope_with_overrides(
            &path,
            &ConfigLoadOverrides::default(),
            &request,
        )
        .expect_err("removed scoped setting must fail");
        let message = error.to_string();
        assert!(message.contains("status_position"));
        assert!(message.contains("bmux.tab_bar"));
        switchy_fs::sync::remove_dir_all(path.parent().expect("config parent")).ok();
    }

    #[test]
    fn scoped_local_config_merges_for_pane_cwd() {
        let global_path = temp_config_path();
        let dir = global_path.parent().expect("temp config parent");
        let project = dir.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(&global_path, "[appearance]\npane_border_style = 'SINGLE'\n")
            .expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            "[appearance]\npane_border_style = 'DOUBLE'\n",
        )
        .expect("write local config");

        let request = ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("pane", &project));
        let config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &request,
        )
        .expect("load scoped config");

        assert!(matches!(
            config.appearance.pane_border_style,
            super::BorderStyle::Double
        ));
        switchy_fs::sync::remove_dir_all(dir).ok();
    }

    #[test]
    fn scoped_local_config_defaults_to_pane_and_new_pane_only() {
        let global_path = temp_config_path();
        let dir = global_path.parent().expect("temp config parent");
        let project = dir.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(&global_path, "[appearance]\npane_border_style = 'SINGLE'\n")
            .expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            "[appearance]\npane_border_style = 'DOUBLE'\n",
        )
        .expect("write local config");

        let global_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("global", project.clone()));
        let global_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &global_request,
        )
        .expect("load global scoped config");
        assert!(matches!(
            global_config.appearance.pane_border_style,
            super::BorderStyle::Single
        ));

        let new_pane_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("new-pane", &project));
        let new_pane_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &new_pane_request,
        )
        .expect("load new-pane scoped config");
        assert!(matches!(
            new_pane_config.appearance.pane_border_style,
            super::BorderStyle::Double
        ));
        switchy_fs::sync::remove_dir_all(dir).ok();
    }

    #[test]
    fn scoped_local_config_metadata_can_override_default_scope() {
        let global_path = temp_config_path();
        let dir = global_path.parent().expect("temp config parent");
        let project = dir.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(&global_path, "[appearance]\npane_border_style = 'SINGLE'\n")
            .expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            "[bmux.config]\ndefault_scope = ['new-pane']\n\n[appearance]\npane_border_style = 'DOUBLE'\n",
        )
        .expect("write local config");

        let pane_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("pane", &project));
        let pane_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &pane_request,
        )
        .expect("load pane scoped config");
        assert!(matches!(
            pane_config.appearance.pane_border_style,
            super::BorderStyle::Single
        ));

        let new_pane_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("new-pane", &project));
        let new_pane_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &new_pane_request,
        )
        .expect("load new-pane scoped config");
        assert!(matches!(
            new_pane_config.appearance.pane_border_style,
            super::BorderStyle::Double
        ));
        switchy_fs::sync::remove_dir_all(dir).ok();
    }

    #[test]
    fn scrollback_behavior_defaults_to_live_without_limits_or_timeout() {
        let config = BmuxConfig::default();
        assert_eq!(config.behavior.scrollback.mode, ScrollbackMode::Live);
        assert_eq!(config.behavior.scrollback.max_frozen_panes, 0);
        assert_eq!(config.behavior.scrollback.auto_unfreeze_after, 0);
        assert!(config.behavior.scrollback.persist_pane_modes);
        assert_eq!(
            config.behavior.scrollback.pane_rules,
            [] as [crate::ScrollbackPaneRule; 0]
        );
    }

    #[test]
    fn log_limits_fall_back_to_the_common_ones_and_then_to_their_defaults() {
        let limits = |toml: &str| {
            let path = temp_config_path();
            switchy_fs::sync::write(&path, toml).expect("write logs config");
            let logs = BmuxConfig::load_from_path(&path)
                .expect("load logs config")
                .logs;
            switchy_fs::sync::remove_dir_all(path.parent().expect("temp config parent")).ok();
            [
                logs.server_limits(),
                logs.client_limits(),
                logs.command_limits(),
            ]
            .map(|limits| (limits.retention_days, limits.max_total_mb))
        };
        assert_eq!(limits(""), [(14, 512), (7, 256), (14, 64)]);
        assert_eq!(
            limits("[logs]\nretention_days = 3\nmax_total_mb = 100\n"),
            [(3, 100); 3]
        );
        assert_eq!(
            limits(
                "[logs]\nretention_days = 3\nmax_total_mb = 100\n[logs.server]\nretention_days = 0\n[logs.client]\nmax_total_mb = 9\n"
            ),
            [(0, 100), (3, 9), (3, 100)]
        );
    }

    #[test]
    fn scrollback_behavior_parses_frozen_mode_and_preserves_zero_sentinels() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            "[behavior.scrollback]\nmode = 'frozen'\nmax_frozen_panes = 0\nauto_unfreeze_after = 0\npersist_pane_modes = true\n\n[[behavior.scrollback.pane_rules]]\nmatch_command = 'journal*'\nmatch_name = 'logs*'\nmatch_shell = '*/fish'\nmode = 'frozen'\n",
        )
        .expect("write scrollback config");

        let config = BmuxConfig::load_from_path(&path).expect("load scrollback config");
        assert_eq!(config.behavior.scrollback.mode, ScrollbackMode::Frozen);
        assert_eq!(config.behavior.scrollback.max_frozen_panes, 0);
        assert_eq!(config.behavior.scrollback.auto_unfreeze_after, 0);
        assert_eq!(config.behavior.scrollback.pane_rules.len(), 1);
        let rule = &config.behavior.scrollback.pane_rules[0];
        assert_eq!(rule.match_command.as_deref(), Some("journal*"));
        assert_eq!(rule.match_name.as_deref(), Some("logs*"));
        assert_eq!(rule.match_shell.as_deref(), Some("*/fish"));
        assert_eq!(rule.mode, ScrollbackMode::Frozen);
        switchy_fs::sync::remove_dir_all(path.parent().expect("temp config parent")).ok();
    }

    #[test]
    fn scoped_overlay_block_applies_only_to_matching_scope() {
        let global_path = temp_config_path();
        let dir = global_path.parent().expect("temp config parent");
        let project = dir.join("project");
        switchy_fs::sync::create_dir_all(&project).expect("create project dir");
        switchy_fs::sync::write(&global_path, "[appearance]\npane_border_style = 'SINGLE'\n")
            .expect("write global config");
        switchy_fs::sync::write(
            project.join("bmux.toml"),
            "[bmux.config]\ndefault_scope = []\n\n[bmux.scopes.pane.config.appearance]\npane_border_style = 'DOUBLE'\n",
        )
        .expect("write local config");

        let pane_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("pane", &project));
        let pane_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &pane_request,
        )
        .expect("load pane scoped config");
        assert!(matches!(
            pane_config.appearance.pane_border_style,
            super::BorderStyle::Double
        ));

        let new_pane_request =
            ScopedConfigLoadRequest::new(ConfigScopeTarget::with_cwd("new-pane", &project));
        let new_pane_config = BmuxConfig::load_from_path_for_scope_with_overrides(
            &global_path,
            &ConfigLoadOverrides::default(),
            &new_pane_request,
        )
        .expect("load new-pane scoped config");
        assert!(matches!(
            new_pane_config.appearance.pane_border_style,
            super::BorderStyle::Single
        ));
        switchy_fs::sync::remove_dir_all(dir).ok();
    }

    #[test]
    fn scheduling_config_defaults_and_docs_match_contract() {
        use crate::ConfigDocSchema as _;

        let config = BmuxConfig::default();
        assert_eq!(
            config.performance.scheduling.mode,
            super::SchedulingMode::Interactive
        );
        assert_eq!(config.performance.scheduling.nice_adjustment, -10);
        assert!(config.performance.scheduling.isolate_pane_children);
        assert!(config.performance.scheduling.systemd_scope);

        assert!(
            super::PerformanceConfig::field_docs()
                .iter()
                .any(|doc| doc.toml_key == "scheduling")
        );

        let sched_keys: Vec<&str> = super::SchedulingConfig::field_docs()
            .iter()
            .map(|doc| doc.toml_key)
            .collect();
        assert!(sched_keys.contains(&"mode"));
        assert!(sched_keys.contains(&"nice_adjustment"));
        assert!(sched_keys.contains(&"isolate_pane_children"));
        assert!(sched_keys.contains(&"systemd_scope"));
    }

    #[test]
    fn scheduling_config_parses_overrides_and_clamps_nice_adjustment() {
        let path = temp_config_path();
        switchy_fs::sync::write(
            &path,
            "[performance.scheduling]\nmode = 'os_default'\nnice_adjustment = -5\nisolate_pane_children = false\nsystemd_scope = false\n",
        )
        .expect("write scheduling config");

        let config = BmuxConfig::load_from_path(&path).expect("load scheduling config");
        assert_eq!(
            config.performance.scheduling.mode,
            super::SchedulingMode::OsDefault
        );
        assert_eq!(config.performance.scheduling.nice_adjustment, -5);
        assert!(!config.performance.scheduling.isolate_pane_children);
        assert!(!config.performance.scheduling.systemd_scope);

        switchy_fs::sync::write(&path, "[performance.scheduling]\nnice_adjustment = -99\n")
            .expect("write too-low nice config");
        let low = BmuxConfig::load_from_path(&path).expect("clamp low nice");
        assert_eq!(low.performance.scheduling.nice_adjustment, -20);

        switchy_fs::sync::write(&path, "[performance.scheduling]\nnice_adjustment = 15\n")
            .expect("write positive nice config");
        let high = BmuxConfig::load_from_path(&path).expect("clamp positive nice");
        assert_eq!(high.performance.scheduling.nice_adjustment, 0);

        switchy_fs::sync::remove_dir_all(path.parent().expect("temp config parent")).ok();
    }
}
