use bmux_config::live::{changed_settings, reload_rules};
use bmux_config::{
    BmuxConfig, CompositionResolution, ConfigCheck, ConfigLoadOverrides, ConfigPaths,
    ConfigProblem, ConfigScopeTarget, ScopedConfigLoadRequest, check_config_files,
    check_config_text, cleared_prefix, load_config_text, quoted_key, update_file,
};
use bmux_config_composition::{Reload, dotted, keys};
use bmux_error::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

use crate::input::{Keymap, canonical_chord_key};
use crate::runtime::attach::runtime::{
    chords_overlap, filtered_attach_keybindings, own_normal_bindings, own_runtime_bindings,
    try_attach_keymap_from_bindings,
};
use crate::runtime::scan_available_plugins;
use crate::runtime::slot::active_config;
use crate::runtime::terminal_doctor::without_prefix;

pub(super) fn run_config_path(as_json: bool) -> Result<u8> {
    let paths = active_config().paths;
    let path = paths.config_file();
    let exists = switchy_fs::exists(&path);

    if as_json {
        let candidates: Vec<serde_json::Value> = paths
            .config_dir_candidates()
            .iter()
            .map(|dir| {
                let file = dir.join("bmux.toml");
                let file_exists = switchy_fs::exists(&file);
                serde_json::json!({
                    "path": file,
                    "exists": file_exists,
                })
            })
            .collect();

        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": path,
                "exists": exists,
                "candidates": candidates,
            }))
            .context("failed to encode config path json")?
        );
        return Ok(0);
    }

    if exists {
        switchy_process::println!("{}", path.display());
    } else {
        switchy_process::println!("{} (does not exist)", path.display());
    }
    Ok(0)
}

pub(super) fn run_config_show(as_json: bool) -> Result<u8> {
    let config = active_config()
        .load()
        .map_err(|e| bmux_error::err!("{e}"))?;

    let value = config
        .display_value()
        .map_err(|e| bmux_error::err!("{e}"))?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&value).context("failed to encode config json")?
        );
        return Ok(0);
    }

    let toml_str =
        bmux_toml::to_string_pretty(&value).context("failed to serialize config to TOML")?;
    switchy_process::print!("{toml_str}");
    Ok(0)
}

pub(super) fn run_config_scope_explain(
    scope: &str,
    cwd: Option<&std::path::Path>,
    as_json: bool,
) -> Result<u8> {
    let active = active_config();
    let cwd = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| switchy_env::current_dir().ok());
    let mut target = ConfigScopeTarget::new(scope.to_string());
    if let Some(cwd) = cwd {
        target = target.cwd(cwd);
    }
    let request = ScopedConfigLoadRequest::new(target);
    let (config, explain) = BmuxConfig::explain_from_path_for_scope_with_overrides(
        &active.file(),
        None,
        &active.overrides,
        &request,
    )
    .map_err(|e| bmux_error::err!("{e}"))?;

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "target_scope": explain.target_scope,
                "cwd": explain.cwd,
                "global_config_path": explain.global_config_path,
                "local_config_filename": explain.local_config_filename,
                "sources": explain.sources,
                "composition": explain.resolution,
                "config": toml_value_to_json(
                    &bmux_toml::to_value(&config).context("failed to serialize config")?,
                ),
            }))
            .context("failed to encode scoped config explain json")?
        );
        return Ok(0);
    }

    switchy_process::println!("scope: {}", explain.target_scope);
    if let Some(cwd) = explain.cwd.as_ref() {
        switchy_process::println!("cwd: {}", cwd.display());
    }
    switchy_process::println!("global config: {}", explain.global_config_path.display());
    switchy_process::println!("local filename: {}", explain.local_config_filename);
    switchy_process::println!("sources:");
    for source in &explain.sources {
        let status = if source.applied { "applied" } else { "skipped" };
        let scopes = if source.scopes.is_empty() {
            "-".to_string()
        } else {
            source.scopes.join(",")
        };
        switchy_process::println!("  - {status:7} [{}] {}", scopes, source.path.display());
    }
    switchy_process::println!(
        "composition layers: {}",
        explain.resolution.layer_order.join(" -> ")
    );
    Ok(0)
}

pub(super) fn run_config_get(key: &str, as_json: bool) -> Result<u8> {
    let config = active_config()
        .load()
        .map_err(|e| bmux_error::err!("{e}"))?;
    let table = bmux_toml::to_value(&config).context("failed to serialize config to TOML value")?;

    let value = resolve_dotted_key(&table, &parse_key(key)?)
        .with_context(|| format!("key not found: {key}"))?;

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&toml_value_to_json(value))
                .context("failed to encode value as json")?
        );
        return Ok(0);
    }

    match value {
        bmux_toml::Value::String(s) => switchy_process::println!("{s}"),
        bmux_toml::Value::Integer(i) => switchy_process::println!("{i}"),
        bmux_toml::Value::Float(f) => switchy_process::println!("{f}"),
        bmux_toml::Value::Boolean(b) => switchy_process::println!("{b}"),
        bmux_toml::Value::Array(_) | bmux_toml::Value::Table(_) => {
            switchy_process::print!(
                "{}",
                bmux_toml::to_string_pretty(value).context("failed to format value as TOML")?
            );
        }
        bmux_toml::Value::Datetime(dt) => switchy_process::println!("{dt}"),
    }
    Ok(0)
}

/// This process's configuration with `profile`, or the one it selects.
fn load_with_profile(profile: Option<&str>) -> Result<(BmuxConfig, CompositionResolution)> {
    let active = active_config();
    BmuxConfig::load_from_path_with_resolution_and_overrides(
        &active.file(),
        profile,
        &active.overrides,
    )
    .map_err(|e| bmux_error::err!("{e}"))
}

pub(super) fn run_config_set(key: &str, raw_value: &str) -> Result<u8> {
    change_config(key, Change::Set(raw_value))
}

pub(super) fn run_config_unset(key: &str) -> Result<u8> {
    change_config(key, Change::Unset)
}

fn change_config(key: &str, change: Change<'_>) -> Result<u8> {
    let active = active_config();
    let path = active.file();
    let mut done = None;
    update_file(&path, |source| {
        let edit = edit_config(&path, source, &active.overrides, key, change, |config| {
            installed_plugin_ids(config, &active.paths)
        })?;
        let warning = check_plugins(&path, &active.paths, &edit)?;
        let text = edit.text.clone();
        done = Some((edit, warning));
        Ok::<_, bmux_error::Error>(text)
    })?;
    let (edit, warning) = done.context("nothing was changed")?;
    match &edit.value {
        Some(value) => switchy_process::println!("{} = {value}", edit.key),
        None => switchy_process::println!("removed {}", edit.key),
    }
    if let Some(warning) = warning {
        switchy_process::eprintln!("bmux warning: {warning}");
    }
    if !edit.remaining.is_empty() {
        switchy_process::eprintln!(
            "bmux warning: {} has other problems:\n{}\n\
             a running bmux that did not start with them takes no change until they are right",
            path.display(),
            problem_lines(&edit.remaining)
        );
    }
    for setting in awaiting_restart(&edit, &active.paths) {
        switchy_process::eprintln!("{setting} takes effect after bmux is restarted");
    }
    Ok(0)
}

/// The settings that `edit` changes and that a running bmux keeps as they are.
fn awaiting_restart(edit: &ConfigEdit, paths: &ConfigPaths) -> Vec<String> {
    let changed = changed_settings(&edit.before, &edit.after);
    if changed.is_empty() {
        return Vec::new();
    }
    // Of the plugins, only those that say so take changed settings while they run.
    let registry = scan_available_plugins(&edit.after, paths).ok();
    let rules = registry.as_ref().map_or_else(
        || reload_rules(None),
        |registry| {
            reload_rules(Some(
                &mut registry
                    .iter()
                    .filter(|plugin| !plugin.declaration.lifecycle.live_settings)
                    .map(|plugin| plugin.declaration.id.as_str()),
            ))
        },
    );
    changed
        .iter()
        .map(|path| keys(&path.iter().map(String::as_str).collect::<Vec<_>>()))
        .filter(|path| rules.class(path) == Reload::Restart)
        .map(|path| dotted(&path))
        .collect()
}

/// Refuse `edit` if the plugins it selects do not work together and it is to blame; else a
/// warning if they do not.
fn check_plugins(
    path: &std::path::Path,
    paths: &ConfigPaths,
    edit: &ConfigEdit,
) -> Result<Option<String>> {
    if !matches!(edit.path[0].as_str(), "plugins" | "composition") {
        return Ok(None);
    }
    let can_start = |config: &BmuxConfig| {
        let registry = scan_available_plugins(config, paths)?;
        super::plugin_runtime::installed::can_start(config, &registry)
    };
    let Err(error) = can_start(&edit.after) else {
        return Ok(None);
    };
    // A selection that is broken already may be repaired in several steps, and choosing a
    // profile that exists may bring up one that was broken before.
    let to_blame = edit.accepted_before || edit.path.iter().any(|part| part == "plugins");
    if to_blame && can_start(&edit.before).is_ok() {
        bmux_error::bail!(
            "{}, because bmux could not start then: {error:#}",
            edit.refused(path)
        );
    }
    Ok(Some(format!("bmux still cannot start: {error:#}")))
}

fn parse_config_source(path: &std::path::Path, source: &str) -> Result<bmux_toml::edit::Document> {
    source.parse().map_err(|error: bmux_toml::Error| {
        bmux_error::err!(
            "{}, line {} is not TOML: {}; correct it in an editor first (the file is unchanged)",
            path.display(),
            error.line().unwrap_or(1),
            error.message()
        )
    })
}

fn problem_lines(problems: &[ConfigProblem]) -> String {
    problems
        .iter()
        .map(|problem| format!("  - {problem}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ids of the plugins bmux finds with `config`.
fn installed_plugin_ids(config: &BmuxConfig, paths: &ConfigPaths) -> BTreeSet<String> {
    let Ok(registry) = scan_available_plugins(config, paths) else {
        return BTreeSet::new();
    };
    registry
        .iter()
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect()
}

/// What to do with a setting.
#[derive(Debug, Clone, Copy)]
enum Change<'a> {
    /// Give it this value, as typed.
    Set(&'a str),
    /// Remove it from the file.
    Unset,
}

/// A checked change to a configuration file's text.
#[derive(Debug)]
struct ConfigEdit {
    text: String,
    path: Vec<String>,
    /// The key and value as written; no value when the key was removed.
    key: String,
    value: Option<String>,
    /// What else is wrong.
    remaining: Vec<ConfigProblem>,
    /// Whether bmux accepts the configuration as it was.
    accepted_before: bool,
    /// The configurations with defaults for what is wrong.
    before: BmuxConfig,
    after: BmuxConfig,
}

impl ConfigEdit {
    fn refused(&self, path: &std::path::Path) -> String {
        let done = if self.value.is_some() {
            "set"
        } else {
            "removed"
        };
        format!(
            "{} is not {done}, and {} is unchanged",
            self.key,
            path.display()
        )
    }
}

/// `source` with `key` changed, or why bmux would not accept that.
fn edit_config(
    path: &std::path::Path,
    source: &str,
    overrides: &ConfigLoadOverrides,
    key: &str,
    change: Change<'_>,
    plugin_ids: impl FnOnce(&BmuxConfig) -> BTreeSet<String>,
) -> Result<ConfigEdit> {
    let document = parse_config_source(path, source)?;
    let written: bmux_toml::Value = bmux_toml::from_str(source)?;
    let ConfigCheck {
        problems: before,
        config,
    } = check_config_text(path, source, Some(overrides));
    let config = config.unwrap_or_default();
    let typed = parse_key(key)?;
    let key = match change {
        Change::Set(_) => resolve_set_key(&typed, &written, || plugin_ids(&config))?,
        Change::Unset => find_key(&written, &typed)
            .with_context(|| format!("{key} is not set in {}", path.display()))?,
    };
    let accepted_before = load_config_text(path, source, Some(overrides)).is_ok();

    // `None` removes the key.
    let attempt =
        |value: Option<bmux_toml::edit::Value>| -> Result<(ConfigEdit, Vec<ConfigProblem>)> {
            let mut document = document.clone();
            let set = value.is_some();
            if let Some(value) = value {
                set_key(&mut document, &key, value)?;
            } else {
                let parts: Vec<_> = key.iter().map(String::as_str).collect();
                bmux_error::ensure!(
                    document.unset(&parts),
                    "{} is part of a list; set the whole list instead",
                    quoted_key(&key)
                );
            }
            let text = document.to_string();
            let edited: bmux_toml::Value =
                bmux_toml::from_str(&text).context("the edited file would not be TOML")?;
            let value = lookup(&edited, &key);
            bmux_error::ensure!(
                value.is_some() == set,
                "the edited file would not have the change"
            );
            let value = value.map(ToString::to_string);
            let after = check_config_text(path, &text, Some(overrides));
            let (new, remaining) = after.problems.into_iter().partition(|problem| {
                let known = before
                    .iter()
                    .any(|old| (&old.path, &old.message) == (&problem.path, &problem.message));
                if !problem.elsewhere && problem.path.starts_with(&key) {
                    return true;
                }
                !known && (accepted_before || !uncovered(problem, &key, &written, &edited))
            });
            let edit = ConfigEdit {
                text,
                path: key.clone(),
                key: quoted_key(&key),
                value,
                remaining,
                accepted_before,
                before: config.clone(),
                after: after.config.unwrap_or_default(),
            };
            Ok((edit, new))
        };

    let value = match change {
        Change::Set(raw) => Some(parse_cli_value(raw)?),
        Change::Unset => None,
    };
    let scalar = value.as_ref().is_some_and(|value| {
        !matches!(
            value,
            bmux_toml::edit::Value::String(_)
                | bmux_toml::edit::Value::Array(_)
                | bmux_toml::edit::Value::InlineTable(_)
        )
    });
    let (edit, new) = attempt(value)?;
    if new.is_empty() {
        return Ok(edit);
    }
    // `256` can be meant for a setting that takes text.
    if let Change::Set(raw) = change
        && scalar
    {
        let (edit, new) = attempt(Some(bmux_toml::edit::Value::from(raw)))?;
        if new.is_empty() {
            return Ok(edit);
        }
    }
    // Its line is one of a text that is not written.
    let new: Vec<_> = new
        .into_iter()
        .map(|problem| ConfigProblem {
            line: None,
            ..problem
        })
        .collect();
    bmux_error::bail!(
        "{}, because bmux would not accept it:\n{}",
        edit.refused(path),
        problem_lines(&new)
    )
}

/// Whether `problem`, which only shows after changing `key`, can have been there before,
/// where another one kept bmux from getting to it: it is about something that stayed as it
/// was.
fn uncovered(
    problem: &ConfigProblem,
    key: &[String],
    written: &bmux_toml::Value,
    edited: &bmux_toml::Value,
) -> bool {
    let same = lookup(written, &problem.path);
    problem.elsewhere
        || !key.starts_with(&problem.path)
            && same.is_some()
            && same == lookup(edited, &problem.path)
}

fn lookup<'v>(value: &'v bmux_toml::Value, path: &[String]) -> Option<&'v bmux_toml::Value> {
    path.iter()
        .try_fold(value, |value, key| value.get(key.as_str()))
}

pub(super) fn run_config_profiles_list(as_json: bool) -> Result<u8> {
    let (_config, resolution) = load_with_profile(None)?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profiles": resolution.available_profiles,
            }))
            .context("failed to encode profiles json")?
        );
    } else {
        for profile in resolution.available_profiles {
            switchy_process::println!("{profile}");
        }
    }
    Ok(0)
}

pub(super) fn run_config_profiles_show(profile: &str, as_json: bool) -> Result<u8> {
    let (config, resolution) = load_with_profile(Some(profile))?;
    let value = bmux_toml::to_value(&config).context("failed to serialize config")?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": profile,
                "resolution": resolution,
                "resolved_config": value,
            }))
            .context("failed to encode profile json")?
        );
    } else {
        switchy_process::println!("profile: {profile}");
        if let Some(source) = resolution.selected_profile_source {
            switchy_process::println!("source: {source}");
        }
        let rendered =
            bmux_toml::to_string_pretty(&value).context("failed to render profile config")?;
        switchy_process::print!("{rendered}");
    }
    Ok(0)
}

pub(super) fn run_config_profiles_resolve(profile: Option<&str>, as_json: bool) -> Result<u8> {
    let (_config, resolution) = load_with_profile(profile)?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&resolution)
                .context("failed to encode resolution json")?
        );
    } else {
        switchy_process::println!(
            "selected_profile: {}",
            resolution.selected_profile.as_deref().unwrap_or("<none>")
        );
        switchy_process::println!(
            "source: {}",
            resolution
                .selected_profile_source
                .as_deref()
                .unwrap_or("<none>")
        );
        if let Some(index) = resolution.matched_auto_select_index {
            switchy_process::println!("matched_auto_select_index: {index}");
        }
        switchy_process::println!("layer_order: {}", resolution.layer_order.join(" -> "));
    }
    Ok(0)
}

pub(super) fn run_config_profiles_explain(profile: Option<&str>, as_json: bool) -> Result<u8> {
    let active = active_config();
    let (_config, explain) = BmuxConfig::load_from_path_with_explain_and_overrides(
        &active.file(),
        profile,
        &active.overrides,
    )
    .map_err(|e| bmux_error::err!("{e}"))?;

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&explain).context("failed to encode explain json")?
        );
        return Ok(0);
    }

    switchy_process::println!(
        "selected_profile: {}",
        explain
            .resolution
            .selected_profile
            .as_deref()
            .unwrap_or("<none>")
    );
    switchy_process::println!(
        "source: {}",
        explain
            .resolution
            .selected_profile_source
            .as_deref()
            .unwrap_or("<none>")
    );
    switchy_process::println!(
        "layer_order: {}",
        explain.resolution.layer_order.join(" -> ")
    );
    switchy_process::println!("applied layers:");
    for layer in &explain.applied_layers {
        if layer.changed_paths.is_empty() {
            switchy_process::println!("  - {}: no changes", layer.layer);
            continue;
        }
        switchy_process::println!(
            "  - {}: {} changed paths",
            layer.layer,
            layer.changed_paths.len()
        );
        for path in layer.changed_paths.iter().take(12) {
            switchy_process::println!("      {path}");
        }
        if layer.changed_paths.len() > 12 {
            switchy_process::println!("      ... {} more", layer.changed_paths.len() - 12);
        }
    }

    Ok(0)
}

pub(super) fn run_config_profiles_diff(from: &str, to: &str, as_json: bool) -> Result<u8> {
    let (from_config, _) = load_with_profile(Some(from))?;
    let (to_config, _) = load_with_profile(Some(to))?;
    let from_value =
        bmux_toml::to_value(&from_config).context("failed to serialize from config")?;
    let to_value = bmux_toml::to_value(&to_config).context("failed to serialize to config")?;
    let changed_paths = diff_toml_paths(&from_value, &to_value);
    let top_level_changes = summarize_top_level_changes(&changed_paths);
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "from": from,
                "to": to,
                "changed_paths": changed_paths,
                "top_level_changes": top_level_changes,
                "from_config": from_value,
                "to_config": to_value,
            }))
            .context("failed to encode diff json")?
        );
    } else {
        switchy_process::println!("from profile: {from}");
        switchy_process::println!("to profile: {to}");
        if changed_paths.is_empty() {
            switchy_process::println!("no differences");
        } else {
            switchy_process::println!("resolved configurations differ");
            switchy_process::println!("changed paths: {}", changed_paths.len());
            if !top_level_changes.is_empty() {
                switchy_process::println!("top-level sections changed:");
                for (section, count) in top_level_changes {
                    switchy_process::println!("  - {section}: {count}");
                }
            }
            for path in changed_paths.iter().take(20) {
                switchy_process::println!("  - {path}");
            }
            if changed_paths.len() > 20 {
                switchy_process::println!("  ... {} more", changed_paths.len() - 20);
            }
        }
    }
    Ok(0)
}

pub(super) fn run_config_profiles_lint(as_json: bool) -> Result<u8> {
    let active = active_config();
    let problems: Vec<_> = check_config_files(&active.paths, &active.overrides)
        .into_iter()
        .flat_map(|(path, problems)| {
            problems
                .into_iter()
                .map(move |problem| format!("{}: {problem}", path.display()))
        })
        .collect();
    if !problems.is_empty() {
        if as_json {
            switchy_process::println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": false,
                    "problem_count": problems.len(),
                    "problems": problems,
                }))
                .context("failed to encode lint json")?
            );
        } else {
            switchy_process::println!("problems: {}", problems.len());
            for problem in problems {
                switchy_process::println!("  - {problem}");
            }
        }
        return Ok(1);
    }
    let (config, resolution) = load_with_profile(None)?;

    let mut warnings = Vec::new();
    config
        .keybindings
        .resolve_timeout()
        .map_err(bmux_error::Error::msg)
        .context("failed resolving keymap timeout")?;
    let keymap = try_attach_keymap_from_bindings(&config, &filtered_attach_keybindings(&config))
        .context("failed compiling modal keymap for lint")?;
    if let Some((set, cleared)) = cleared_prefix(&active.file(), &active.overrides)
        .map_err(|error| bmux_error::err!("{error}"))?
    {
        warnings.push(format!(
            "profile '{cleared}' turns off the prefix key that '{set}' sets; extend '{set}' after it, or set keybindings.prefix"
        ));
    }
    warnings.extend(unreachable_mode_warnings(&config, &keymap));
    warnings.extend(global_vs_mode_conflict_warnings(&config));
    warnings.extend(global_vs_runtime_conflict_warnings(&config, &keymap));
    warnings.extend(normal_vs_runtime_conflict_warnings(&config));
    warnings.extend(keymap.overlap_warnings());

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "problem_count": 0,
                "problems": [],
                "available_profiles": resolution.available_profiles,
                "warning_count": warnings.len(),
                "warnings": warnings,
            }))
            .context("failed to encode lint json")?
        );
    } else {
        switchy_process::println!(
            "ok: {} profiles validated",
            resolution.available_profiles.len()
        );
        if warnings.is_empty() {
            switchy_process::println!("lint warnings: none");
        } else {
            switchy_process::println!("lint warnings: {}", warnings.len());
            for warning in warnings {
                switchy_process::println!("  - {warning}");
            }
        }
    }
    Ok(0)
}

pub(super) fn run_config_profiles_evaluate(as_json: bool) -> Result<u8> {
    let (_config, resolution) = load_with_profile(None)?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&resolution).context("failed to encode evaluate json")?
        );
    } else {
        switchy_process::println!(
            "selected profile: {}",
            resolution.selected_profile.as_deref().unwrap_or("<none>")
        );
        if let Some(index) = resolution.matched_auto_select_index {
            switchy_process::println!("matched auto_select rule: {index}");
        }
    }
    Ok(0)
}

pub(super) fn run_config_profiles_switch(
    profile: &str,
    dry_run: bool,
    as_json: bool,
) -> Result<u8> {
    let (before_config, before_resolution) = load_with_profile(None)?;
    let (after_config, after_resolution) = load_with_profile(Some(profile))?;

    let before_value =
        bmux_toml::to_value(&before_config).context("failed to serialize previous config")?;
    let after_value =
        bmux_toml::to_value(&after_config).context("failed to serialize switched config")?;
    let changed_paths = diff_toml_paths(&before_value, &after_value);

    if !dry_run {
        run_config_profiles_set_active(profile)?;
    }

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": dry_run,
                "requested_profile": profile,
                "previous_profile": before_resolution.selected_profile,
                "next_profile": after_resolution.selected_profile,
                "changed_paths": changed_paths,
                "changed_path_count": changed_paths.len(),
                "wrote_config": !dry_run,
            }))
            .context("failed to encode switch json")?
        );
        return Ok(0);
    }

    if dry_run {
        switchy_process::println!("dry-run: switch_profile {profile}");
    } else {
        switchy_process::println!("switched active profile to {profile}");
    }
    switchy_process::println!("changed paths: {}", changed_paths.len());
    for path in changed_paths.iter().take(16) {
        switchy_process::println!("  - {path}");
    }
    if changed_paths.len() > 16 {
        switchy_process::println!("  ... {} more", changed_paths.len() - 16);
    }

    Ok(0)
}

pub(super) fn run_config_profiles_set_active(profile: &str) -> Result<()> {
    run_config_profiles_set_active_at_path(profile, &active_config().file()).map(|_| ())
}

/// Make `profile` the active one in the file at `path`; returns the file's text before and
/// after.
pub(super) fn run_config_profiles_set_active_at_path(
    profile: &str,
    path: &std::path::Path,
) -> Result<(String, String)> {
    let mut texts = (String::new(), String::new());
    update_file(path, |source| {
        let mut document = parse_config_source(path, source)?;
        set_key(
            &mut document,
            &["composition".to_string(), "active_profile".to_string()],
            bmux_toml::edit::Value::from(profile),
        )
        .context("failed setting composition.active_profile")?;
        texts = (source.to_owned(), document.to_string());
        Ok::<_, bmux_error::Error>(texts.1.clone())
    })?;
    Ok(texts)
}

/// One part of a dotted key as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyPart {
    name: String,
    /// A quoted part is a whole key; others may be pieces of one with dots.
    quoted: bool,
}

/// The parts of a dotted key. As in TOML, a part in quotes may hold dots; unlike there, a
/// part without quotes may hold anything else (`keybindings.global.alt+x`).
fn parse_key(key: &str) -> Result<Vec<KeyPart>> {
    let mut parts = Vec::new();
    let mut rest = key;
    loop {
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''));
        let end = if let Some(quote) = quote {
            let mut escaped = false;
            let close = rest[1..].find(|c| {
                let closes = c == quote && !escaped;
                escaped = quote == '"' && c == '\\' && !escaped;
                closes
            });
            close.with_context(|| format!("missing closing {quote} in key: {key}"))? + 2
        } else {
            rest.find('.').unwrap_or(rest.len())
        };
        let (part, after) = rest.split_at(end);
        let name = if quote.is_some() {
            let parsed: bmux_toml::Table = bmux_toml::from_str(&format!("part = {part}"))
                .with_context(|| format!("invalid quotes in key: {key}"))?;
            parsed["part"].as_str().unwrap_or_default().to_string()
        } else {
            part.to_string()
        };
        if name.is_empty() {
            bmux_error::bail!("a part of the key is empty: {key:?}");
        }
        parts.push(KeyPart {
            name,
            quoted: quote.is_some(),
        });
        if after.is_empty() {
            return Ok(parts);
        }
        rest = after
            .strip_prefix('.')
            .with_context(|| format!("expected a dot after {part} in key: {key}"))?;
    }
}

/// Every key that the first parts can be: the most parts first.
fn joined(parts: &[KeyPart]) -> impl Iterator<Item = (String, &[KeyPart])> {
    let whole = if parts.first().is_some_and(|part| part.quoted) {
        1
    } else {
        parts.iter().take_while(|part| !part.quoted).count()
    };
    (1..=whole).rev().map(move |count| {
        let names: Vec<_> = parts[..count]
            .iter()
            .map(|part| part.name.as_str())
            .collect();
        (names.join("."), &parts[count..])
    })
}

/// The key in `value` that `key` is, where keys with dots (plugin ids) need no quotes.
fn find_key(value: &bmux_toml::Value, key: &[KeyPart]) -> Option<Vec<String>> {
    if key.is_empty() {
        return Some(Vec::new());
    }
    let table = value.as_table()?;
    joined(key).find_map(|(name, rest)| {
        let mut path = find_key(table.get(&name)?, rest)?;
        path.insert(0, name);
        Some(path)
    })
}

/// The value at `key`, found like [`find_key`].
fn resolve_dotted_key<'a>(
    value: &'a bmux_toml::Value,
    key: &[KeyPart],
) -> Option<&'a bmux_toml::Value> {
    lookup(value, &find_key(value, key)?)
}

/// The key to write for the parts typed: a plugin id becomes one part, found among the
/// installed plugins and those the file names.
fn resolve_set_key(
    parts: &[KeyPart],
    written: &bmux_toml::Value,
    plugin_ids: impl FnOnce() -> BTreeSet<String>,
) -> Result<Vec<String>> {
    let names: Vec<_> = parts.iter().map(|part| part.name.clone()).collect();
    let by_plugin = parts
        .windows(2)
        .position(|pair| {
            pair[0].name == "plugins" && matches!(pair[1].name.as_str(), "settings" | "sources")
        })
        .map(|index| index + 2)
        // A key named like that in some other table is no plugin table.
        .filter(|start| *start == 2 || names[0] == "composition");
    let Some(start) = by_plugin.filter(|start| parts.get(*start).is_some_and(|id| !id.quoted))
    else {
        return Ok(names);
    };
    let mut known = plugin_ids();
    let table = names[..start]
        .iter()
        .try_fold(written, |value, name| value.get(name.as_str()));
    if let Some(table) = table.and_then(bmux_toml::Value::as_table) {
        known.extend(table.keys().cloned());
    }
    let Some((id, rest)) = joined(&parts[start..]).find(|(id, _)| known.contains(id)) else {
        let typed = quoted_key(&names[..start]);
        bmux_error::bail!(
            "no installed plugin's id starts `{}`; if the id is right, write it in quotes: \
             {typed}.\"PLUGIN.ID\".KEY",
            names[start..].join(".")
        );
    };
    let mut key = names[..start].to_vec();
    key.push(id);
    key.extend(rest.iter().map(|part| part.name.clone()));
    Ok(key)
}

fn toml_value_to_json(value: &bmux_toml::Value) -> serde_json::Value {
    match value {
        bmux_toml::Value::String(s) => serde_json::Value::String(s.clone()),
        bmux_toml::Value::Integer(i) => serde_json::json!(i),
        bmux_toml::Value::Float(f) => serde_json::json!(f),
        bmux_toml::Value::Boolean(b) => serde_json::json!(b),
        bmux_toml::Value::Datetime(dt) => serde_json::Value::String(dt.to_string()),
        bmux_toml::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(toml_value_to_json).collect())
        }
        bmux_toml::Value::Table(tbl) => {
            let map = tbl
                .iter()
                .map(|(k, v)| (k.clone(), toml_value_to_json(v)))
                .collect();
            serde_json::Value::Object(map)
        }
    }
}

fn collect_toml_diff_paths(
    before: Option<&bmux_toml::Value>,
    after: Option<&bmux_toml::Value>,
    prefix: &str,
    out: &mut BTreeSet<String>,
) {
    match (before, after) {
        (None, None) => {}
        (Some(left), Some(right)) if left == right => {}
        (Some(bmux_toml::Value::Table(left)), Some(bmux_toml::Value::Table(right))) => {
            let keys = left
                .keys()
                .chain(right.keys())
                .cloned()
                .collect::<BTreeSet<_>>();
            for key in keys {
                let next_prefix = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_toml_diff_paths(left.get(&key), right.get(&key), &next_prefix, out);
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

fn diff_toml_paths(before: &bmux_toml::Value, after: &bmux_toml::Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    collect_toml_diff_paths(Some(before), Some(after), "", &mut out);
    out.into_iter().collect()
}

fn summarize_top_level_changes(changed_paths: &[String]) -> Vec<(String, usize)> {
    let mut counts = BTreeMap::<String, usize>::new();
    for path in changed_paths {
        let section = path
            .split('.')
            .next()
            .map_or_else(|| path.clone(), std::string::ToString::to_string);
        *counts.entry(section).or_default() += 1;
    }
    counts.into_iter().collect()
}

fn unreachable_mode_warnings(config: &BmuxConfig, keymap: &Keymap) -> Vec<String> {
    let reachable = keymap.reachable_modes();
    config
        .keybindings
        .modes
        .keys()
        .map(|mode_id| bmux_config::KeyBindingConfig::canonical_mode_id(mode_id))
        .filter(|mode_id| !reachable.contains(mode_id))
        .map(|mode_id| {
            format!(
                "mode '{mode_id}' is unreachable from initial_mode '{}'",
                config.keybindings.initial_mode
            )
        })
        .collect()
}

fn global_vs_mode_conflict_warnings(config: &BmuxConfig) -> Vec<String> {
    let global = config
        .keybindings
        .global
        .keys()
        .map(|key| canonical_chord_key(key))
        .collect::<BTreeSet<_>>();
    let mut warnings = Vec::new();
    for (mode_id, mode) in &config.keybindings.modes {
        for key in mode.bindings.keys() {
            let canonical = canonical_chord_key(key);
            if global.contains(&canonical) {
                warnings.push(format!(
                    "global chord '{canonical}' overrides mode '{mode_id}' chord '{key}'"
                ));
            }
        }
    }
    warnings
}

/// Runtime chords that a global one covers: after the prefix, or bare in mode `normal`.
fn global_vs_runtime_conflict_warnings(config: &BmuxConfig, keymap: &Keymap) -> Vec<String> {
    let keys = &config.keybindings;
    let prefix = keys.prefix.trim();
    let normal = keymap.reachable_modes().contains("normal");
    let mut warnings = Vec::new();
    for global in keys.global.keys().map(|key| canonical_chord_key(key)) {
        for runtime in without_prefix(&canonical_chord_key(prefix), keys.runtime.clone()).keys() {
            if normal && global == *runtime {
                warnings.push(format!(
                    "global chord '{global}' overrides keybindings.runtime chord '{runtime}' in mode 'normal'"
                ));
            }
            if !prefix.is_empty() && global == canonical_chord_key(&format!("{prefix} {runtime}")) {
                warnings.push(format!(
                    "global chord '{global}' overrides keybindings.runtime chord '{runtime}' after the prefix"
                ));
            }
        }
    }
    warnings
}

/// Keys of mode `normal` and of the runtime table, neither of them defaults, that cannot both
/// work: the mode's win, there and, where no key enters it, after the prefix.
fn normal_vs_runtime_conflict_warnings(config: &BmuxConfig) -> Vec<String> {
    let runtime = own_runtime_bindings(&config.keybindings);
    let mut warnings = Vec::new();
    for (normal, does) in own_normal_bindings(&config.keybindings) {
        for (chord, action) in &runtime {
            let same = canonical_chord_key(&normal) == *chord && does == *action;
            if !same && chords_overlap(&normal, chord) {
                warnings.push(format!(
                    "mode 'normal' chord '{normal}' overrides keybindings.runtime chord '{chord}'"
                ));
            }
        }
    }
    warnings
}

/// A value as TOML writes it. What TOML has no value for is a string, unless it starts like
/// a list, table or quoted string, where that would hide a mistake.
fn parse_cli_value(raw: &str) -> Result<bmux_toml::edit::Value> {
    use bmux_toml::edit::{Document, Value};
    if raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false") {
        return Ok(Value::from(raw.eq_ignore_ascii_case("true")));
    }
    let text = raw.trim();
    // One value and nothing after it, such as another line or a comment.
    let parsed = format!("value = {text}\n")
        .parse::<Document>()
        .and_then(|mut document| {
            let value = document
                .root_mut()
                .get("value")
                .and_then(|item| item.as_value())
                .cloned();
            bmux_toml::from_str::<bmux_toml::Table>(&format!("value = [{text}]")).map(|table| {
                value.filter(|_| table["value"].as_array().is_some_and(|a| a.len() == 1))
            })
        });
    match parsed {
        // `inf` and `nan` are words before they are numbers.
        Ok(Some(value)) if value.as_float().is_none_or(f64::is_finite) => Ok(value),
        Err(error) if text.starts_with(['[', '{', '"', '\'']) => {
            bmux_error::bail!("{raw} is not a TOML value: {}", error.message())
        }
        _ => Ok(Value::from(raw)),
    }
}

fn set_key(
    document: &mut bmux_toml::edit::Document,
    key: &[String],
    value: bmux_toml::edit::Value,
) -> Result<()> {
    let parts: Vec<_> = key.iter().map(String::as_str).collect();
    document.set(&parts, value).map_err(|length| {
        bmux_error::err!(
            "{} is not a table in the file, so {} cannot be set in it",
            quoted_key(&key[..length]),
            quoted_key(key)
        )
    })
}

#[cfg(test)]
mod tests {
    #[allow(clippy::wildcard_imports)]
    use super::*;

    #[test]
    fn lint_names_runtime_keys_that_another_table_covers() {
        let warnings = |source: &str| {
            let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let file = dir.path().join("bmux.toml");
            std::fs::write(&file, source).unwrap();
            let config = BmuxConfig::load_from_path(&file).unwrap();
            let bindings =
                crate::runtime::attach::runtime::filtered_attach_keybindings_from_registry(
                    &config, None,
                );
            let keymap = try_attach_keymap_from_bindings(&config, &bindings).unwrap();
            let mut warnings = global_vs_runtime_conflict_warnings(&config, &keymap);
            warnings.extend(normal_vs_runtime_conflict_warnings(&config));
            warnings
        };
        assert_eq!(warnings(""), [""; 0]);
        let tmux = "[composition]\nactive_profile = \"tmux_compat\"\n";
        assert_eq!(warnings(tmux), [""; 0]);
        assert_eq!(
            warnings(
                "[keybindings.runtime]\ny = \"quit\"\ne = \"quit\"\nw = \"quit\"\n\
                 [keybindings.modes.normal.bindings]\n\
                 y = \"detach\"\n\"e x\" = \"detach\"\nw = \"quit\"\n"
            ),
            [
                "mode 'normal' chord 'e x' overrides keybindings.runtime chord 'e'",
                "mode 'normal' chord 'y' overrides keybindings.runtime chord 'y'",
            ]
        );
        let global = "[keybindings.global]\n\"ctrl+a d\" = \"quit\"\nd = \"quit\"\n";
        let after =
            "global chord 'ctrl+a d' overrides keybindings.runtime chord 'd' after the prefix";
        assert_eq!(warnings(global), [after]);
        assert_eq!(
            warnings(&format!(
                "[keybindings]\ninitial_mode = \"normal\"\n{global}"
            )),
            [
                after,
                "global chord 'd' overrides keybindings.runtime chord 'd' in mode 'normal'",
            ]
        );
    }

    #[test]
    fn resolve_dotted_key_traverses_nested_tables() {
        let input: bmux_toml::Value = bmux_toml::from_str(
            r"
            [plugins]
            max_loaded = 2
            [behavior]
            [behavior.mouse]
            enabled = true
            ",
        )
        .unwrap();

        let get = |key: &str| resolve_dotted_key(&input, &parse_key(key).unwrap());
        assert_eq!(
            get("plugins.max_loaded"),
            Some(&bmux_toml::Value::Integer(2))
        );
        assert_eq!(
            get("behavior.mouse.enabled"),
            Some(&bmux_toml::Value::Boolean(true))
        );
        assert!(get("nonexistent.key").is_none());
    }

    #[test]
    fn get_finds_keys_with_dots() {
        let input: bmux_toml::Value =
            bmux_toml::from_str("[a.\"b.c\"]\nd = 1\n[a.b]\nc.e = 2\n").unwrap();
        for (key, value) in [
            ("a.b.c.d", Some(1)),
            ("a.\"b.c\".d", Some(1)),
            ("a.'b.c'.d", Some(1)),
            ("a.b.c.e", Some(2)),
            ("a.\"b.c\".e", None),
            ("a.\"b\".c.d", None),
        ] {
            let found = resolve_dotted_key(&input, &parse_key(key).unwrap());
            assert_eq!(found.and_then(bmux_toml::Value::as_integer), value, "{key}");
        }
        for key in ["", "a.", ".a", "a..b", "a.\"b", "a.\"b\"c", "\"\""] {
            assert!(parse_key(key).is_err(), "{key}");
        }
    }

    #[test]
    #[allow(clippy::approx_constant)] // 3.14 is a test value, not an approximation of PI
    fn parse_cli_value_detects_types() {
        let parse = |raw: &str| parse_cli_value(raw).unwrap();
        assert!(parse("true").as_bool().unwrap());
        assert!(!parse("false").as_bool().unwrap());
        assert!(!parse("FALSE").as_bool().unwrap());
        assert_eq!(parse("42").as_integer().unwrap(), 42);
        assert!((parse("3.14").as_float().unwrap() - 3.14).abs() < f64::EPSILON);
        assert_eq!(parse("\"42\"").as_str().unwrap(), "42");
        assert!(matches!(
            parse("[\"a\", 1]"),
            bmux_toml::edit::Value::Array(_)
        ));
        for text in [
            "hello", "nan", "a = b", "#fff", "1\nx = 2", "1 # one", "1, 2", "",
        ] {
            assert_eq!(parse(text).as_str(), Some(text));
        }
        for raw in ["[1, ", "{ a = }", "\"a", "[bmux.tabs]"] {
            assert!(parse_cli_value(raw).is_err(), "{raw}");
        }
    }

    fn change(source: &str, key: &str, change: Change<'_>) -> Result<ConfigEdit> {
        // Not the default file, so no other layer of this machine is read.
        edit_config(
            std::path::Path::new("/nonexistent/bmux.toml"),
            source,
            &ConfigLoadOverrides::default(),
            key,
            change,
            |_| BTreeSet::from(["bmux.tab_bar".to_string(), "bmux.tabs".to_string()]),
        )
    }

    fn edit(source: &str, key: &str, value: &str) -> Result<ConfigEdit> {
        change(source, key, Change::Set(value))
    }

    #[test]
    fn edits_keep_comments() {
        assert_eq!(
            edit(
                "# mine\n[behavior.mouse] # rodent\nenabled = false # why\n",
                "behavior.mouse.enabled",
                "true"
            )
            .unwrap()
            .text,
            "# mine\n[behavior.mouse] # rodent\nenabled = true # why\n"
        );
    }

    #[test]
    fn plugin_ids_are_one_part_of_the_key() {
        for key in [
            "plugins.settings.bmux.tab_bar.height",
            "plugins.settings.\"bmux.tab_bar\".height",
        ] {
            let edit = edit("", key, "2").unwrap();
            assert_eq!(edit.key, "plugins.settings.\"bmux.tab_bar\".height");
            let config: BmuxConfig = bmux_toml::from_str(&edit.text).unwrap();
            let settings = config.plugin_settings("bmux.tab_bar").unwrap();
            assert_eq!(settings["height"].as_integer(), Some(2));
        }
        // One the file names is known too; any other needs quotes.
        let source = "[plugins.settings.\"my.own\"]\n";
        assert!(edit(source, "plugins.settings.my.own.x", "1").is_ok());
        let error = edit("", "plugins.settings.my.own.x", "1").unwrap_err();
        assert!(error.to_string().contains("quotes"), "{error}");
        assert!(edit("", "plugins.settings.\"my.own\".x", "1").is_ok());
    }

    #[test]
    fn what_bmux_would_not_accept_is_refused() {
        for (key, value, reason) in [
            ("plugins.disabled", "bmux.tabs", "expected a list"),
            ("plugins.disabled", "[1]", "expected a string"),
            ("behaviour.mouse.enabled", "true", "did you mean `behavior`"),
            ("behavior.mouse.enable", "true", "`behavior.mouse.enabled`"),
            ("general.scrollback_limit", "0", "not accepted"),
            ("keybindings.global.alt+z", "abcdefé", "abcdefé"),
            ("composition.active_profile", "nobody", "no such profile"),
            ("composition.active_profile", "", "must not be empty"),
        ] {
            let error = edit("", key, value).unwrap_err().to_string();
            assert!(error.contains(reason), "{key}: {error}");
        }
    }

    #[test]
    fn a_broken_file_is_repaired_one_setting_at_a_time() {
        let broken = "[plugins]\ndisabled = \"x\"\n[general]\nserver_timeout = \"y\"\n";
        assert!(edit(broken, "plugins.disabled", "z").is_err());
        let first = edit(broken, "plugins.disabled", "[\"bmux.tabs\"]").unwrap();
        assert_eq!(first.remaining.len(), 1, "{:?}", first.remaining);
        let second = edit(&first.text, "general.server_timeout", "5000").unwrap();
        assert!(second.remaining.is_empty(), "{:?}", second.remaining);
    }

    #[test]
    fn a_repair_is_not_refused_for_what_it_uncovers() {
        let profile = "composition.active_profile";
        let limit = "general.scrollback_limit";
        let text = "[composition]\nactive_profile = \"nobody\"\n[general]\nscrollback_limit = 0\n";
        for steps in [
            [(profile, "vim"), (limit, "5")],
            [(limit, "5"), (profile, "vim")],
        ] {
            let first = edit(text, steps[0].0, steps[0].1).unwrap();
            assert_eq!(first.remaining.len(), 1, "{:?}", first.remaining);
            let second = edit(&first.text, steps[1].0, steps[1].1).unwrap();
            assert!(second.remaining.is_empty(), "{:?}", second.remaining);
        }
        // What is still wrong hides nothing about the setting itself.
        assert!(edit(&text.replace('0', "5"), limit, "0").is_err());

        // Two wrong values in one profile.
        let patch = "composition.profiles.mine.patch.general";
        let text = format!(
            "[composition]\nactive_profile = \"mine\"\n[{patch}]\nscrollback_limit = 0\nserver_timeout = 0\n"
        );
        for (one, other) in [
            ("scrollback_limit", "server_timeout"),
            ("server_timeout", "scrollback_limit"),
        ] {
            let first = edit(&text, &format!("{patch}.{one}"), "5").unwrap();
            assert_eq!(first.remaining.len(), 1, "{:?}", first.remaining);
            assert!(first.remaining[0].to_string().contains(other));
            let second = edit(&first.text, &format!("{patch}.{other}"), "5").unwrap();
            assert!(second.remaining.is_empty(), "{:?}", second.remaining);
        }

        // Choosing a profile that is wrong itself: a step forward only for a file that bmux
        // does not accept anyway.
        let broken = text.replace("\"mine\"", "\"nobody\"");
        let edit_profile = |text: &str| edit(text, profile, "mine");
        assert_eq!(edit_profile(&broken).unwrap().remaining.len(), 2);
        assert!(edit_profile(&text.replace("\"mine\"", "\"vim\"")).is_err());
    }

    #[test]
    fn a_setting_can_be_removed() {
        for (text, key, expected) in [
            (
                "# mine\n[status_bar]\nenabled = true\n",
                "status_bar",
                "# mine\n",
            ),
            (
                "[appearance]\nstatus_position = \"top\"\n",
                "appearance.status_position",
                "[appearance]\n",
            ),
            (
                "[plugins.settings.\"bmux.tab_bar\"]\nheight = 1\n",
                "plugins.settings.bmux.tab_bar.height",
                "[plugins.settings.\"bmux.tab_bar\"]\n",
            ),
            // Not a plugin's id, which is what is wrong with it.
            (
                "[plugins.settings.bmux.tab_bar]\nheight = 1\n",
                "plugins.settings.bmux",
                "",
            ),
        ] {
            let edit = change(text, key, Change::Unset).unwrap();
            assert_eq!((edit.text.as_str(), edit.value), (expected, None));
            assert!(edit.remaining.is_empty(), "{:?}", edit.remaining);
        }
        let error = change("", "general.shell", Change::Unset).unwrap_err();
        assert!(error.to_string().contains("is not set in"), "{error}");
    }

    #[test]
    fn numbers_can_be_text_where_text_is_wanted() {
        let edit = edit("", "behavior.pane_term", "256").unwrap();
        assert_eq!(edit.value.as_deref(), Some("\"256\""));
    }
}
