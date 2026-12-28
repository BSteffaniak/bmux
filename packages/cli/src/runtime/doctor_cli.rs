use bmux_config::{BmuxConfig, ConfigPaths, ConfigProblem, ConfigProblemKind, check_config_files};
use bmux_error::{Context, Result};
use bmux_plugin::PluginRegistry;
use std::path::PathBuf;

use super::slot::{ActiveConfig, active_config};
use super::{
    ConnectionContext, check_terminfo_available, current_cli_build_id, effective_enabled_plugins,
    fetch_server_status, plugin_host_metadata, read_server_runtime_metadata, resolve_pane_term,
    scan_available_plugins, terminal_profile_name,
};

pub(super) async fn run_doctor(as_json: bool) -> Result<u8> {
    let active = active_config();

    let has_warnings = if as_json {
        let report = build_doctor_report(&active).await;
        let w = report.has_warnings;
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json())
                .context("failed to encode doctor report as json")?
        );
        w
    } else {
        run_doctor_text(&active).await?
    };

    Ok(u8::from(has_warnings))
}

// ── text output ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)]
async fn run_doctor_text(active: &ActiveConfig) -> Result<bool> {
    let paths = &active.paths;
    let mut warnings = false;

    // 0. This build: version and release build flavour (`bmux-flavour`).
    print_info(
        "build",
        &format!(
            "bmux {}, {} build",
            env!("CARGO_PKG_VERSION"),
            bmux_cli_schema::build_flavour().unwrap_or("plain")
        ),
    );

    // 1. Config file
    let config_path = paths.config_file();
    let (config, load_error) = match active.load() {
        Ok(config) => (Some(config), None),
        Err(error) => (None, Some(error)),
    };
    let problems = config_problems(config.as_ref(), active);
    if let Some(error) = &load_error {
        print_warn(
            "config",
            &format!(
                "{} (cannot be used: {})",
                config_path.display(),
                error
                    .to_string()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        );
        warnings = true;
    } else if switchy_fs::exists(&config_path) {
        print_ok("config", &format!("{}", config_path.display()));
    } else {
        print_info(
            "config",
            &format!("{} (does not exist)", config_path.display()),
        );
    }
    for (path, problem) in &problems {
        print_warn("config", &located(path, problem));
        warnings = true;
    }

    // 2. Config paths
    let dir_checks = [
        ("config", paths.config_dir.clone()),
        ("data", paths.data_dir.clone()),
        ("runtime", paths.runtime_dir.clone()),
        ("state", paths.state_dir()),
        ("logs", paths.logs_dir()),
    ];
    let mut missing_dirs = Vec::new();
    for (label, dir) in &dir_checks {
        if !switchy_fs::exists(dir) {
            missing_dirs.push(*label);
        }
    }
    if missing_dirs.is_empty() {
        print_ok("paths", "config, data, runtime, state, logs");
    } else {
        print_warn(
            "paths",
            &format!("missing directories: {}", missing_dirs.join(", ")),
        );
        warnings = true;
    }

    // 3. Server status
    let status = if config.is_some() {
        fetch_server_status(ConnectionContext::default()).await
    } else {
        Ok(None)
    };
    match status {
        Ok(Some(status)) if status.running => {
            let meta = read_server_runtime_metadata();
            let version_str = meta
                .as_ref()
                .ok()
                .and_then(|m| m.as_ref())
                .map_or_else(|| "unknown".to_string(), |m| m.version.clone());
            let pid_str = meta
                .as_ref()
                .ok()
                .and_then(|m| m.as_ref())
                .map_or_else(|| "?".to_string(), |m| m.pid.to_string());

            print_ok(
                "server",
                &format!("running (pid {pid_str}, v{version_str})"),
            );

            // Check for stale build
            if let Ok(Some(meta)) = &meta
                && let Ok(cli_build_id) = current_cli_build_id()
                && meta.build_id != cli_build_id
            {
                print_warn(
                    "server",
                    "stale build detected (server build differs from CLI)",
                );
                warnings = true;
            }
        }
        _ if config.is_none() => {
            print_info("server", "not checked: connecting needs a valid config");
        }
        _ => {
            print_info("server", "not running");
        }
    }

    // 4. Terminfo
    match check_terminfo_available("bmux-256color") {
        Some(true) => print_ok("terminfo", "bmux-256color installed"),
        Some(false) => {
            print_warn(
                "terminfo",
                "bmux-256color not installed (run: bmux terminal install-terminfo)",
            );
            warnings = true;
        }
        None => {
            print_warn("terminfo", "could not check (infocmp not available)");
            warnings = true;
        }
    }

    // 5. Terminal profile
    if let Some(config) = &config {
        let configured_term = &config.behavior.pane_term;
        let resolution = resolve_pane_term(configured_term);
        let profile_name = terminal_profile_name(resolution.profile);

        if resolution.warnings.is_empty() {
            print_ok(
                "terminal",
                &format!("{} (profile: {profile_name})", resolution.pane_term),
            );
        } else {
            print_warn(
                "terminal",
                &format!(
                    "{} (profile: {profile_name}) -- {}",
                    resolution.pane_term,
                    resolution.warnings.join("; ")
                ),
            );
            warnings = true;
        }
    }

    // 6. Plugin health
    if let Some(config) = &config {
        match inspect_plugin_activation(config, paths) {
            Ok((enabled, compat_issues)) => {
                if compat_issues.is_empty() {
                    if enabled.is_empty() {
                        print_info("plugins", "none enabled");
                    } else {
                        print_ok(
                            "plugins",
                            &format!("{} enabled ({})", enabled.len(), enabled.join(", ")),
                        );
                    }
                } else {
                    print_warn(
                        "plugins",
                        &format!(
                            "{} enabled, {} incompatible ({})",
                            enabled.len(),
                            compat_issues.len(),
                            compat_issues.join(", ")
                        ),
                    );
                    warnings = true;
                }
            }
            Err(e) => {
                print_warn("plugins", &format!("failed to scan: {e:#}"));
                warnings = true;
            }
        }
    }

    Ok(warnings)
}

/// What is wrong with the configuration files, and with the plugin ids in the loaded
/// `config`: `[plugins.settings.bmux.tab_bar]` sets something for no plugin.
fn config_problems(
    config: Option<&BmuxConfig>,
    active: &ActiveConfig,
) -> Vec<(PathBuf, ConfigProblem)> {
    let paths = &active.paths;
    let mut problems: Vec<_> = check_config_files(paths, &active.overrides)
        .into_iter()
        .flat_map(|(path, problems)| {
            problems
                .into_iter()
                .map(move |problem| (path.clone(), problem))
        })
        .collect();
    let Some(config) = config else {
        return problems;
    };
    let Ok(registry) = scan_available_plugins(config, paths) else {
        return problems;
    };
    let file = paths.config_file();
    let text = switchy_fs::sync::read_to_string(&file).unwrap_or_default();
    for (id, settings) in &config.plugins.settings {
        if registry.get(id).is_some() {
            continue;
        }
        let key = ["plugins", "settings", id.as_str()];
        // Only what this file says; another layer's would have no line here.
        let line = bmux_toml::line_of(&text, &key).filter(|_| {
            bmux_toml::from_str::<bmux_toml::Value>(&text).is_ok_and(|value| {
                key.iter()
                    .try_fold(&value, |value, key| value.get(*key))
                    .is_some()
            })
        });
        if line.is_none() {
            continue;
        }
        let split = settings.as_table().and_then(|table| {
            table
                .keys()
                .map(|key| format!("{id}.{key}"))
                .find(|id| registry.get(id).is_some())
        });
        let message = split.map_or_else(
            || "no installed plugin has this id".to_string(),
            |id| format!("no installed plugin has this id; did you mean \"{id}\", in quotes?"),
        );
        problems.push((
            file.clone(),
            ConfigProblem {
                kind: ConfigProblemKind::UnknownKey,
                path: key.map(str::to_owned).to_vec(),
                line,
                message,
                elsewhere: false,
            },
        ));
    }
    problems
}

fn located(path: &std::path::Path, problem: &ConfigProblem) -> String {
    format!("{}: {problem}", path.display())
}

// ── JSON output ─────────────────────────────────────────────────────────

struct DoctorReport {
    has_warnings: bool,
    config: DoctorConfigCheck,
    paths: DoctorPathsCheck,
    server: DoctorServerCheck,
    terminfo: DoctorTerminfoCheck,
    terminal: DoctorTerminalCheck,
    plugins: DoctorPluginsCheck,
}

impl DoctorReport {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "build": {
                "version": env!("CARGO_PKG_VERSION"),
                "flavour": bmux_cli_schema::build_flavour().unwrap_or("plain"),
            },
            "config": self.config.to_json(),
            "paths": self.paths.to_json(),
            "server": self.server.to_json(),
            "terminfo": self.terminfo.to_json(),
            "terminal": self.terminal.to_json(),
            "plugins": self.plugins.to_json(),
        })
    }
}

struct DoctorConfigCheck {
    path: PathBuf,
    exists: bool,
    valid: bool,
    error: Option<String>,
    problems: Vec<(PathBuf, ConfigProblem)>,
}

impl DoctorConfigCheck {
    fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "path": self.path,
            "exists": self.exists,
            "valid": self.valid,
            "problems": self
                .problems
                .iter()
                .map(|(path, problem)| {
                    serde_json::json!({
                        "file": path,
                        "line": problem.line,
                        "key": bmux_config::quoted_key(&problem.path),
                        "kind": match problem.kind {
                            ConfigProblemKind::Syntax => "syntax",
                            ConfigProblemKind::UnknownKey => "unknown_key",
                            ConfigProblemKind::Invalid => "invalid",
                        },
                        "message": problem.message,
                        "elsewhere": problem.elsewhere,
                    })
                })
                .collect::<Vec<_>>(),
        });
        if let Some(e) = &self.error {
            obj["error"] = serde_json::Value::String(e.clone());
        }
        obj
    }
}

struct DoctorPathsCheck {
    dirs: Vec<(String, PathBuf, bool)>,
}

impl DoctorPathsCheck {
    fn to_json(&self) -> serde_json::Value {
        let map: serde_json::Map<String, serde_json::Value> = self
            .dirs
            .iter()
            .map(|(label, path, exists)| {
                (
                    label.clone(),
                    serde_json::json!({ "path": path, "exists": exists }),
                )
            })
            .collect();
        serde_json::Value::Object(map)
    }
}

struct DoctorServerCheck {
    checked: bool,
    running: bool,
    pid: Option<u32>,
    version: Option<String>,
    stale_build: bool,
}

impl DoctorServerCheck {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "checked": self.checked,
            "running": self.running,
            "pid": self.pid,
            "version": self.version,
            "stale_build": self.stale_build,
        })
    }
}

struct DoctorTerminfoCheck {
    installed: Option<bool>,
}

impl DoctorTerminfoCheck {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "bmux_256color_installed": self.installed,
        })
    }
}

struct DoctorTerminalCheck {
    configured_term: String,
    effective_term: String,
    profile: String,
    warnings: Vec<String>,
}

impl DoctorTerminalCheck {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "configured_term": self.configured_term,
            "effective_term": self.effective_term,
            "profile": self.profile,
            "warnings": self.warnings,
        })
    }
}

// A broken enabled set can prevent `plugin doctor` itself from activating.
// Inspect registry metadata without loading plugin code or executing commands.
fn inspect_plugin_activation(
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Result<(Vec<String>, Vec<String>)> {
    let registry = scan_available_plugins(config, paths)?;
    super::plugin_runtime::installed::can_start(config, &registry)?;
    let enabled = effective_enabled_plugins(config, &registry);
    let host = plugin_host_metadata();
    let incompatible = enabled
        .iter()
        .filter(|id| {
            registry
                .get(id)
                .is_some_and(|p| !PluginRegistry::compatibility_report(p, &host).is_loadable())
        })
        .cloned()
        .collect();
    Ok((enabled, incompatible))
}

struct DoctorPluginsCheck {
    enabled: Vec<String>,
    incompatible: Vec<String>,
    scan_error: Option<String>,
}

impl DoctorPluginsCheck {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled_count": self.enabled.len(),
            "enabled": self.enabled,
            "incompatible": self.incompatible,
            "scan_error": self.scan_error,
        })
    }
}

#[allow(clippy::too_many_lines)]
async fn build_doctor_report(active: &ActiveConfig) -> DoctorReport {
    let paths = &active.paths;
    let mut has_warnings = false;

    // Config
    let config_path = paths.config_file();
    let config_exists = switchy_fs::exists(&config_path);
    let (config, config_error) = match active.load() {
        Ok(config) => (Some(config), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let config_problems = config_problems(config.as_ref(), active);
    has_warnings |= config_error.is_some() || !config_problems.is_empty();

    // Paths
    let dir_entries = vec![
        ("config".to_string(), paths.config_dir.clone()),
        ("data".to_string(), paths.data_dir.clone()),
        ("runtime".to_string(), paths.runtime_dir.clone()),
        ("state".to_string(), paths.state_dir()),
        ("logs".to_string(), paths.logs_dir()),
    ];
    let dirs: Vec<(String, PathBuf, bool)> = dir_entries
        .into_iter()
        .map(|(label, path)| {
            let exists = switchy_fs::exists(&path);
            if !exists {
                // Note: we set has_warnings below through a mutable ref pattern
            }
            (label, path, exists)
        })
        .collect();
    if dirs.iter().any(|(_, _, exists)| !exists) {
        has_warnings = true;
    }

    // Server; connecting needs a valid configuration.
    let status = if config.is_some() {
        fetch_server_status(ConnectionContext::default()).await
    } else {
        Ok(None)
    };
    let (server_running, server_pid, server_version, stale_build) = match status {
        Ok(Some(status)) if status.running => {
            let meta = read_server_runtime_metadata();
            let pid = meta.as_ref().ok().and_then(|m| m.as_ref()).map(|m| m.pid);
            let version = meta
                .as_ref()
                .ok()
                .and_then(|m| m.as_ref())
                .map(|m| m.version.clone());
            let stale = meta
                .as_ref()
                .ok()
                .and_then(|m| m.as_ref())
                .and_then(|m| {
                    current_cli_build_id()
                        .ok()
                        .map(|cli_id| m.build_id != cli_id)
                })
                .unwrap_or(false);
            if stale {
                has_warnings = true;
            }
            (true, pid, version, stale)
        }
        _ => (false, None, None, false),
    };

    // Terminfo
    let terminfo_installed = check_terminfo_available("bmux-256color");
    if terminfo_installed != Some(true) {
        has_warnings = true;
    }

    // Terminal
    let config_ref = config.clone().unwrap_or_default();
    let configured_term = config_ref.behavior.pane_term;
    let resolution = resolve_pane_term(&configured_term);
    let profile_name = terminal_profile_name(resolution.profile).to_string();
    if !resolution.warnings.is_empty() {
        has_warnings = true;
    }

    // Plugins
    #[allow(clippy::option_if_let_else)]
    // Nested match with side effects reads better than map_or_else
    let (plugin_enabled, plugin_incompatible, plugin_scan_error) = match &config {
        Some(cfg) => match inspect_plugin_activation(cfg, paths) {
            Ok((enabled, incompatible)) => {
                if !incompatible.is_empty() {
                    has_warnings = true;
                }
                (enabled, incompatible, None)
            }
            Err(e) => {
                has_warnings = true;
                (Vec::new(), Vec::new(), Some(format!("{e:#}")))
            }
        },
        None => (Vec::new(), Vec::new(), None),
    };

    DoctorReport {
        has_warnings,
        config: DoctorConfigCheck {
            path: config_path,
            exists: config_exists,
            valid: config.is_some(),
            error: config_error,
            problems: config_problems,
        },
        paths: DoctorPathsCheck { dirs },
        server: DoctorServerCheck {
            checked: config.is_some(),
            running: server_running,
            pid: server_pid,
            version: server_version,
            stale_build,
        },
        terminfo: DoctorTerminfoCheck {
            installed: terminfo_installed,
        },
        terminal: DoctorTerminalCheck {
            configured_term,
            effective_term: resolution.pane_term,
            profile: profile_name,
            warnings: resolution.warnings,
        },
        plugins: DoctorPluginsCheck {
            enabled: plugin_enabled,
            incompatible: plugin_incompatible,
            scan_error: plugin_scan_error,
        },
    }
}

// ── output helpers ──────────────────────────────────────────────────────

fn print_ok(step: &str, message: &str) {
    switchy_process::println!("[OK]   {step}: {message}");
}

fn print_warn(step: &str, message: &str) {
    switchy_process::println!("[WARN] {step}: {message}");
}

fn print_info(step: &str, message: &str) {
    switchy_process::println!("[INFO] {step}: {message}");
}
