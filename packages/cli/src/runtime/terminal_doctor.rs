use bmux_cli_schema::TraceFamily;
use bmux_config::{BmuxConfig, ConfigPaths, ResolvedTimeout, TerminfoAutoInstall};
use bmux_error::{Context, Result};
use switchy_process::Command as ProcessCommand;
use switchy_process::IsTerminal as _;

use super::attach::runtime::{
    describe_timeout, effective_attach_keybindings, filtered_attach_keybindings,
    normalize_attach_keybinding_sets, outer_paste_capture_enabled, try_attach_keymap_from_bindings,
};
use super::{
    ProtocolDirection, ProtocolProfile, ProtocolTraceEvent, TerminalProfile,
    effective_enabled_plugins, primary_da_for_profile, protocol_profile_name,
    scan_available_plugins, secondary_da_for_profile, supported_query_names,
};
use crate::input::canonical_chord_key;

pub(super) fn run_terminal_install_terminfo(yes: bool, check_only: bool) -> Result<u8> {
    let configured = BmuxConfig::load().map_or_else(
        |_| "bmux-256color".to_string(),
        |cfg| cfg.behavior.pane_term,
    );
    run_terminal_install_terminfo_configured(yes, check_only, &configured)
}

pub(super) fn run_terminal_install_terminfo_selected(
    yes: bool,
    check_only: bool,
    config: &BmuxConfig,
) -> Result<u8> {
    run_terminal_install_terminfo_configured(yes, check_only, &config.behavior.pane_term)
}

fn run_terminal_install_terminfo_configured(
    yes: bool,
    check_only: bool,
    configured: &str,
) -> Result<u8> {
    let is_installed = check_terminfo_available("bmux-256color") == Some(true);

    if check_only {
        if is_installed {
            switchy_process::println!("bmux-256color terminfo is installed");
            return Ok(0);
        }
        switchy_process::println!("bmux-256color terminfo is not installed");
        return Ok(1);
    }

    if is_installed {
        switchy_process::println!("bmux-256color terminfo is already installed");
        return Ok(0);
    }

    if !yes && switchy_process::stdin().is_terminal() {
        switchy_process::println!("bmux-256color terminfo is missing.");
        switchy_process::println!("Install now? [Y/n]");
        let mut answer = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(switchy_process::stdin()),
            &mut answer,
        )
        .context("failed reading install confirmation")?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if trimmed == "n" || trimmed == "no" {
            switchy_process::println!("skipped terminfo installation");
            return Ok(0);
        }
    }

    install_bmux_terminfo()?;
    if check_terminfo_available("bmux-256color") == Some(true) {
        switchy_process::println!("installed terminfo entry: bmux-256color");
        if configured != "bmux-256color" {
            switchy_process::println!("note: current config pane_term is '{configured}'");
        }
        Ok(0)
    } else {
        bmux_error::bail!("terminfo install completed but bmux-256color is still unavailable")
    }
}

pub(super) const fn bracketed_paste_status(config_enabled: bool) -> (&'static str, bool, bool) {
    let available = cfg!(feature = "bracketed-paste");
    let effective = outer_paste_capture_enabled(config_enabled);
    let status = if effective {
        "enabled"
    } else if available {
        "disabled"
    } else {
        "unavailable"
    };
    (status, available, effective)
}

pub(super) fn run_terminal_doctor(
    as_json: bool,
    include_trace: bool,
    trace_limit: usize,
    trace_family: Option<TraceFamily>,
    trace_pane: Option<u16>,
) -> Result<u8> {
    let config = match BmuxConfig::load() {
        Ok(config) => config,
        Err(error) => {
            switchy_process::println!(
                "bmux terminal doctor warning: failed to load config ({error}); using defaults"
            );
            BmuxConfig::default()
        }
    };

    run_terminal_doctor_with_config(
        &config,
        &ConfigPaths::default(),
        TerminalDoctorOptions {
            as_json,
            include_trace,
            trace_limit,
            trace_family,
            trace_pane,
        },
    )
}

pub(super) fn run_terminal_doctor_selected(
    state: &super::plugin_runtime::RuntimeCommandState,
    as_json: bool,
    include_trace: bool,
    trace_limit: usize,
    trace_family: Option<TraceFamily>,
    trace_pane: Option<u16>,
) -> Result<u8> {
    run_terminal_doctor_with_config(
        &state.config,
        &state.paths,
        TerminalDoctorOptions {
            as_json,
            include_trace,
            trace_limit,
            trace_family,
            trace_pane,
        },
    )
}

#[derive(Clone, Copy)]
struct TerminalDoctorOptions {
    as_json: bool,
    include_trace: bool,
    trace_limit: usize,
    trace_family: Option<TraceFamily>,
    trace_pane: Option<u16>,
}

#[allow(clippy::too_many_lines)] // Keep the diagnostic report and both output formats coherent.
fn run_terminal_doctor_with_config(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    options: TerminalDoctorOptions,
) -> Result<u8> {
    let TerminalDoctorOptions {
        as_json,
        include_trace,
        trace_limit,
        trace_family,
        trace_pane,
    } = options;
    let (bracketed_paste_status, bracketed_paste_available, bracketed_paste_effective) =
        bracketed_paste_status(config.behavior.bracketed_paste);
    let pointer_capability =
        bmux_attach_pipeline::pointer_capabilities::PointerShapeCapability::detect();
    let pointer_effective = config.behavior.mouse.pointer_shapes
        && pointer_capability
            != bmux_attach_pipeline::pointer_capabilities::PointerShapeCapability::Unsupported;
    let configured_term = config.behavior.pane_term.clone();
    let effective = resolve_pane_term(&configured_term);
    let protocol_profile = protocol_profile_for_terminal_profile(effective.profile);
    let last_declined_prompt_epoch_secs = last_prompt_decline_epoch_secs();
    let trace_data = if include_trace {
        load_protocol_trace_at(&paths.protocol_trace_file(), 10_000)?
    } else {
        ProtocolTraceData::default()
    };
    let trace_events =
        filter_trace_events(&trace_data.events, trace_family, trace_pane, trace_limit);

    if as_json {
        let payload = serde_json::json!({
            "configured_pane_term": configured_term,
            "effective_pane_term": effective.pane_term,
            "terminal_profile": terminal_profile_name(effective.profile),
            "protocol_profile": protocol_profile_name(protocol_profile),
            "primary_da_reply": String::from_utf8_lossy(primary_da_for_profile(protocol_profile)),
            "secondary_da_reply": String::from_utf8_lossy(secondary_da_for_profile(protocol_profile)),
            "supported_queries": supported_query_names(),
            "bracketed_paste": {
                "scope": "outer-terminal capture",
                "semantic_delivery": true,
                "destination_mode_encoding": true,
                "compiled": bracketed_paste_available,
                "configured": config.behavior.bracketed_paste,
                "effective": bracketed_paste_effective,
            },
            "pointer_shapes": {
                "configured": config.behavior.mouse.pointer_shapes,
                "host_capability": pointer_capability.as_str(),
                "effective": pointer_effective,
            },
            "fallback_chain": effective.fallback_chain,
            "terminfo_check": {
                "attempted": effective.terminfo_checked,
                "available": effective.terminfo_available,
            },
            "terminfo_checks": effective
                .terminfo_checks
                .iter()
                .map(|(term, available)| serde_json::json!({
                    "term": term,
                    "available": available,
                }))
                .collect::<Vec<_>>(),
            "warnings": effective.warnings,
            "terminfo_auto_install": {
                "policy": terminfo_auto_install_name(config.behavior.terminfo_auto_install),
                "prompt_cooldown_days": config.behavior.terminfo_prompt_cooldown_days,
                "last_declined_prompt_epoch_secs": last_declined_prompt_epoch_secs,
            },
            "trace": if include_trace {
                serde_json::json!({
                    "events": trace_events,
                    "limit": trace_limit,
                    "dropped": trace_data.dropped,
                    "applied_filters": {
                        "family": trace_family.map(trace_family_name),
                        "pane": trace_pane,
                    },
                })
            } else {
                serde_json::Value::Null
            },
        });
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .context("failed to encode terminal doctor json")?
        );
        return Ok(0);
    }

    switchy_process::println!("bmux terminal doctor");
    switchy_process::println!(
        "pointer shapes: configured={}, host={}, effective={pointer_effective}",
        config.behavior.mouse.pointer_shapes,
        pointer_capability.as_str(),
    );
    switchy_process::println!("configured pane TERM: {configured_term}");
    switchy_process::println!("effective pane TERM: {}", effective.pane_term);
    switchy_process::println!(
        "terminal profile: {}",
        terminal_profile_name(effective.profile)
    );
    switchy_process::println!(
        "protocol profile: {}",
        protocol_profile_name(protocol_profile)
    );
    switchy_process::println!(
        "primary DA reply: {}",
        String::from_utf8_lossy(primary_da_for_profile(protocol_profile))
    );
    switchy_process::println!(
        "secondary DA reply: {}",
        String::from_utf8_lossy(secondary_da_for_profile(protocol_profile))
    );
    switchy_process::println!(
        "terminfo auto-install policy: {} (cooldown {} days)",
        terminfo_auto_install_name(config.behavior.terminfo_auto_install),
        config.behavior.terminfo_prompt_cooldown_days
    );
    if let Some(epoch) = last_declined_prompt_epoch_secs {
        switchy_process::println!("last declined terminfo prompt (epoch secs): {epoch}");
    }
    switchy_process::println!("supported queries: {}", supported_query_names().join(", "));
    switchy_process::println!(
        "outer-terminal paste capture: {} (compiled: {}, configured: {})",
        bracketed_paste_status,
        if bracketed_paste_available {
            "yes"
        } else {
            "no"
        },
        if config.behavior.bracketed_paste {
            "enabled"
        } else {
            "disabled"
        }
    );
    switchy_process::println!("fallback chain: {}", effective.fallback_chain.join(" -> "));
    if effective.terminfo_checked {
        switchy_process::println!(
            "terminfo available: {}",
            if effective.terminfo_available {
                "yes"
            } else {
                "no"
            }
        );
        for (term, available) in &effective.terminfo_checks {
            switchy_process::println!(
                "terminfo check {term}: {}",
                match available {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "unknown",
                }
            );
        }
    }
    for warning in effective.warnings {
        switchy_process::println!("warning: {warning}");
    }

    if include_trace {
        switchy_process::println!("trace events (latest {trace_limit}):");
        switchy_process::println!("trace dropped events: {}", trace_data.dropped);
        if trace_family.is_some() || trace_pane.is_some() {
            switchy_process::println!(
                "trace filters: family={} pane={}",
                trace_family.map_or("any", trace_family_name),
                trace_pane.map_or_else(|| "any".to_string(), |pane| pane.to_string())
            );
        }
        if trace_events.is_empty() {
            if trace_data.events.is_empty() {
                switchy_process::println!("  (no events found)");
            } else {
                switchy_process::println!("  (no events matched active filters)");
            }
        }
        for event in trace_events {
            let pane = event
                .pane_id
                .map_or_else(|| "-".to_string(), |id| id.to_string());
            switchy_process::println!(
                "  [{}] pane={} {}:{} {} {}",
                event.timestamp_ms,
                pane,
                event.family,
                event.name,
                match event.direction {
                    ProtocolDirection::Query => "query",
                    ProtocolDirection::Reply => "reply",
                },
                event.decoded.replace('\u{1b}', "<ESC>")
            );
        }
    }

    Ok(0)
}

/// Keybindings the enabled plugins under `paths` propose. Scanning another
/// root (the process's default paths for an isolated attach) would read a
/// different user's plugins.
pub(super) fn plugin_keybinding_proposals(
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
) {
    let registry = match scan_available_plugins(config, paths) {
        Ok(registry) => registry,
        Err(error) => {
            switchy_process::eprintln!(
                "bmux warning: failed loading plugin keybinding proposals ({error}); continuing without plugin keybinding defaults"
            );
            return (
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
            );
        }
    };
    plugin_keybinding_proposals_from_registry(config, &registry)
}

pub(super) fn plugin_keybinding_proposals_from_registry(
    config: &BmuxConfig,
    registry: &bmux_plugin::PluginRegistry,
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
) {
    let enabled_plugins = effective_enabled_plugins(config, registry)
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let mut runtime = std::collections::BTreeMap::new();
    let mut global = std::collections::BTreeMap::new();
    let mut scroll = std::collections::BTreeMap::new();

    for plugin in registry.iter() {
        if !enabled_plugins.contains(plugin.declaration.id.as_str()) {
            continue;
        }
        for (chord, action) in &plugin.manifest.keybindings.runtime {
            runtime
                .entry(chord.clone())
                .or_insert_with(|| action.clone());
        }
        for (chord, action) in &plugin.manifest.keybindings.global {
            global
                .entry(chord.clone())
                .or_insert_with(|| action.clone());
        }
        for (chord, action) in &plugin.manifest.keybindings.scroll {
            scroll
                .entry(chord.clone())
                .or_insert_with(|| action.clone());
        }
    }

    (runtime, global, scroll)
}

/// Canonicalize the chord keys in a keybinding map so that aliases resolve to
/// the same canonical form (e.g. `"shift+left"` and `"shift+arrow_left"` both
/// become `"shift+arrow_left"`).  When two raw keys collapse to the same
/// canonical key, the last inserted value wins (matching `BTreeMap::extend`
/// semantics).
fn canonicalize_keybindings(
    bindings: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    bindings
        .into_iter()
        .map(|(chord_str, action)| (crate::input::canonical_chord_key(&chord_str), action))
        .collect()
}

/// The canonical chords of a runtime table. They follow the prefix, so one written with it
/// (`ctrl+a p`) means the rest of it, and wins over a default on that.
pub(super) fn without_prefix(
    prefix: &str,
    runtime: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let (with, mut without): (
        std::collections::BTreeMap<_, _>,
        std::collections::BTreeMap<_, _>,
    ) = canonicalize_keybindings(runtime)
        .into_iter()
        .partition(|(chord, _)| after_prefix(prefix, chord).is_some());
    without.extend(with.into_iter().filter_map(|(chord, action)| {
        after_prefix(prefix, &chord).map(|rest| (rest.to_owned(), action))
    }));
    without
}

/// What follows `prefix` in `chord`, both canonical; `None` if it does not start with it.
fn after_prefix<'c>(prefix: &str, chord: &'c str) -> Option<&'c str> {
    (!prefix.is_empty())
        .then(|| chord.strip_prefix(prefix)?.strip_prefix(' '))
        .flatten()
}

pub(super) fn merged_runtime_keybindings(
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
) {
    merged_keybindings_with_proposals(config, plugin_keybinding_proposals(config, paths))
}

pub(super) type KeybindingProposals = (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
);
fn merged_keybindings_from_registry(
    config: &BmuxConfig,
    registry: Option<&bmux_plugin::PluginRegistry>,
) -> KeybindingProposals {
    registry.map_or_else(
        // The keymap doctor runs as this process's own command.
        || merged_runtime_keybindings(config, &ConfigPaths::default()),
        |registry| {
            merged_keybindings_with_proposals(
                config,
                plugin_keybinding_proposals_from_registry(config, registry),
            )
        },
    )
}

/// Whether the configuration binds `chord` in a mode, other than by default.
fn mode_binds(config: &BmuxConfig, defaults: &BmuxConfig, chord: &str) -> bool {
    config.keybindings.modes.iter().any(|(mode, bindings)| {
        let default = defaults.keybindings.mode_config(mode);
        bindings.bindings.iter().any(|(bound, action)| {
            crate::input::canonical_chord_key(bound) == chord
                && default.and_then(|default| default.bindings.get(bound)) != Some(action)
        })
    })
}

/// Defaults, then plugin proposals, then the configuration's own bindings. A
/// plugin's global proposal gives way to a mode's binding of the same chord,
/// which it would hide.
pub(super) fn merged_keybindings_with_proposals(
    config: &BmuxConfig,
    proposals: KeybindingProposals,
) -> KeybindingProposals {
    let defaults = BmuxConfig::default();
    let (plugin_runtime, plugin_global, plugin_scroll) = proposals;

    let prefix = canonical_chord_key(config.keybindings.prefix.trim());
    let mut runtime = canonicalize_keybindings(defaults.keybindings.runtime.clone());
    runtime.extend(without_prefix(&prefix, plugin_runtime));
    runtime.extend(without_prefix(&prefix, config.keybindings.runtime.clone()));

    let mut plugin_global = canonicalize_keybindings(plugin_global);
    plugin_global.retain(|chord, _| !mode_binds(config, &defaults, chord));
    let mut global = canonicalize_keybindings(defaults.keybindings.global.clone());
    global.extend(plugin_global);
    global.extend(canonicalize_keybindings(config.keybindings.global.clone()));

    let mut scroll = canonicalize_keybindings(defaults.keybindings.scroll);
    let configured = canonicalize_keybindings(config.keybindings.scroll.clone());
    // A configuration without scroll bindings of its own has the defaults in their place.
    let has_defaults = scroll.keys().all(|chord| configured.contains_key(chord));
    let own = configured
        .into_iter()
        .filter(|(chord, action)| !has_defaults || scroll.get(chord) != Some(action))
        .collect::<std::collections::BTreeMap<_, _>>();
    scroll.retain(|chord, action| !gives_way(chord, action, config, &global));
    scroll.extend(canonicalize_keybindings(plugin_scroll));
    scroll.extend(own);

    // The prefix key is the configuration's choice: on it, a default or a proposal gives way.
    let defaults = BmuxConfig::default().keybindings;
    for (merged, default, configured) in [
        (&mut global, defaults.global, &config.keybindings.global),
        (&mut scroll, defaults.scroll, &config.keybindings.scroll),
    ] {
        let action = |bindings: std::collections::BTreeMap<String, String>| {
            canonicalize_keybindings(bindings).remove(&prefix)
        };
        let own = action(configured.clone());
        if own.is_none() || own == action(default) {
            merged.remove(&prefix);
        }
    }

    (runtime, global, scroll)
}

/// Whether a default scroll key gives way to the configuration's other bindings: to longer chords
/// that start with it, which scroll mode would otherwise cut off (`ctrl+f n`), and to a binding of
/// the key itself among keys that are typed (`ctrl+b` for a mode of commands). In a mode that
/// types nothing every key is a command. A key that leaves scroll mode gives way only to a longer
/// chord (`escape x`), not to a binding of the key itself.
fn gives_way(
    chord: &str,
    action: &str,
    config: &BmuxConfig,
    global: &std::collections::BTreeMap<String, String>,
) -> bool {
    let starts = format!("{chord} ");
    let leaves = action == "exit_scroll_mode";
    let taken_by = |other: &str, typed: bool| {
        other.starts_with(&starts) || (typed && !leaves && other == chord)
    };
    global.keys().any(|other| taken_by(other, true))
        || config.keybindings.modes.values().any(|mode| {
            mode.bindings
                .keys()
                .any(|other| taken_by(&crate::input::canonical_chord_key(other), mode.passthrough))
        })
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct ProtocolTraceFile {
    pub(super) dropped: usize,
    pub(super) events: Vec<ProtocolTraceEvent>,
}

#[derive(Debug, Default)]
pub(super) struct ProtocolTraceData {
    pub(super) dropped: usize,
    pub(super) events: Vec<ProtocolTraceEvent>,
}

fn load_protocol_trace_at(path: &std::path::Path, limit: usize) -> Result<ProtocolTraceData> {
    if !switchy_fs::exists(path) {
        return Ok(ProtocolTraceData::default());
    }
    let bytes = switchy_fs::sync::read(path)
        .with_context(|| format!("failed reading protocol trace file at {}", path.display()))?;
    let file: ProtocolTraceFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("failed parsing protocol trace file at {}", path.display()))?;
    if limit == 0 || file.events.len() <= limit {
        return Ok(ProtocolTraceData {
            dropped: file.dropped,
            events: file.events,
        });
    }
    let start = file.events.len().saturating_sub(limit);
    Ok(ProtocolTraceData {
        dropped: file.dropped,
        events: file.events.into_iter().skip(start).collect(),
    })
}

pub(super) fn filter_trace_events(
    events: &[ProtocolTraceEvent],
    family: Option<TraceFamily>,
    pane: Option<u16>,
    limit: usize,
) -> Vec<ProtocolTraceEvent> {
    let mut filtered: Vec<ProtocolTraceEvent> = events
        .iter()
        .filter(|event| {
            let family_matches =
                family.is_none_or(|value| event.family == trace_family_name(value));
            let pane_matches = pane.is_none_or(|value| event.pane_id == Some(value));
            family_matches && pane_matches
        })
        .cloned()
        .collect();
    if limit > 0 && filtered.len() > limit {
        let start = filtered.len().saturating_sub(limit);
        filtered = filtered.split_off(start);
    }
    filtered
}

pub(super) const fn trace_family_name(family: TraceFamily) -> &'static str {
    match family {
        TraceFamily::Csi => "csi",
        TraceFamily::Osc => "osc",
        TraceFamily::Dcs => "dcs",
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Default)]
pub(super) struct TerminfoPromptStateFile {
    pub(super) last_declined_epoch_secs: Option<u64>,
}

pub(super) fn install_bmux_terminfo() -> Result<()> {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../terminfo/bmux-256color.terminfo");
    if !switchy_fs::exists(&source) {
        bmux_error::bail!("terminfo source file not found at {}", source.display());
    }

    let output = ProcessCommand::new("tic")
        .arg("-x")
        .arg(&source)
        .output()
        .context("failed to execute tic")?;
    if !output.status.success() {
        bmux_error::bail!(
            "tic failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub(super) const fn terminfo_auto_install_name(policy: TerminfoAutoInstall) -> &'static str {
    match policy {
        TerminfoAutoInstall::Ask => "ask",
        TerminfoAutoInstall::Always => "always",
        TerminfoAutoInstall::Never => "never",
    }
}

pub(super) fn last_prompt_decline_epoch_secs() -> Option<u64> {
    let path = bmux_config::ConfigPaths::default().terminfo_prompt_state_file();
    let bytes = switchy_fs::sync::read(path).ok()?;
    let state: TerminfoPromptStateFile = serde_json::from_slice(&bytes).ok()?;
    state.last_declined_epoch_secs
}

pub(super) struct PaneTermResolution {
    pub(super) pane_term: String,
    pub(super) profile: TerminalProfile,
    pub(super) warnings: Vec<String>,
    pub(super) terminfo_checked: bool,
    pub(super) terminfo_available: bool,
    pub(super) fallback_chain: Vec<String>,
    pub(super) terminfo_checks: Vec<(String, Option<bool>)>,
}

pub(super) fn resolve_pane_term(configured: &str) -> PaneTermResolution {
    resolve_pane_term_with_checker(configured, check_terminfo_available)
}

pub(super) fn resolve_pane_term_with_checker<F>(
    configured: &str,
    mut checker: F,
) -> PaneTermResolution
where
    F: FnMut(&str) -> Option<bool>,
{
    let configured_trimmed = configured.trim();
    let configured_normalized = if configured_trimmed.is_empty() {
        "bmux-256color".to_string()
    } else {
        configured_trimmed.to_string()
    };

    let mut warnings = Vec::new();
    if configured_trimmed.is_empty() {
        warnings.push("behavior.pane_term is empty; falling back to bmux-256color".to_string());
    }

    let fallback_chain = vec!["xterm-256color".to_string(), "screen-256color".to_string()];
    let mut terminfo_checks = Vec::new();
    let mut pane_term = configured_normalized;

    let configured_check = checker(&pane_term);
    terminfo_checks.push((pane_term.clone(), configured_check));

    if configured_check == Some(false) {
        let mut selected_fallback = None;
        for candidate in &fallback_chain {
            if candidate == &pane_term {
                continue;
            }
            let check = checker(candidate);
            terminfo_checks.push((candidate.clone(), check));
            if check == Some(true) {
                selected_fallback = Some(candidate.clone());
                break;
            }
        }

        if let Some(fallback) = selected_fallback {
            warnings.push(format!(
                "pane TERM '{}' not installed; using '{}' (fallback chain: {})",
                pane_term,
                fallback,
                fallback_chain.join(", ")
            ));
            if pane_term == "bmux-256color" {
                warnings.push(
                    "install bmux terminfo with scripts/install-terminfo.sh to use bmux-256color"
                        .to_string(),
                );
            }
            pane_term = fallback;
        } else {
            warnings.push(format!(
                "pane TERM '{}' not installed and no fallback available (checked: {})",
                pane_term,
                fallback_chain.join(", ")
            ));
        }
    } else if configured_check.is_none() {
        warnings.push(format!(
            "could not verify terminfo for pane TERM '{pane_term}'; continuing without fallback checks"
        ));
    }

    let profile = profile_for_term(&pane_term);

    let effective_terminfo_available = terminfo_checks
        .iter()
        .find_map(|(term, available)| (term == &pane_term).then_some(*available))
        .flatten();

    if profile == TerminalProfile::Conservative {
        warnings.push(format!(
            "pane TERM '{pane_term}' uses conservative capability profile; compatibility depends on host terminfo"
        ));
    }

    PaneTermResolution {
        pane_term,
        profile,
        warnings,
        terminfo_checked: terminfo_checks
            .iter()
            .any(|(_, available)| available.is_some()),
        terminfo_available: effective_terminfo_available.unwrap_or(false),
        fallback_chain,
        terminfo_checks,
    }
}

pub(super) fn profile_for_term(term: &str) -> TerminalProfile {
    let normalized = term.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "bmux" | "bmux-256color" => TerminalProfile::Bmux256Color,
        "screen" | "screen-256color" | "tmux" | "tmux-256color" => TerminalProfile::Screen256Color,
        "xterm" | "xterm-color" | "xterm-256color" | "xterm-direct" => {
            TerminalProfile::Xterm256Color
        }
        _ => TerminalProfile::Conservative,
    }
}

pub(super) const fn terminal_profile_name(profile: TerminalProfile) -> &'static str {
    match profile {
        TerminalProfile::Bmux256Color => "bmux-256color",
        TerminalProfile::Screen256Color => "screen-256color-compatible",
        TerminalProfile::Xterm256Color => "xterm-256color-compatible",
        TerminalProfile::Conservative => "conservative",
    }
}

pub(super) const fn protocol_profile_for_terminal_profile(
    profile: TerminalProfile,
) -> ProtocolProfile {
    match profile {
        TerminalProfile::Bmux256Color => ProtocolProfile::Bmux,
        TerminalProfile::Screen256Color => ProtocolProfile::Screen,
        TerminalProfile::Xterm256Color => ProtocolProfile::Xterm,
        TerminalProfile::Conservative => ProtocolProfile::Conservative,
    }
}

pub(super) fn check_terminfo_available(term: &str) -> Option<bool> {
    let output = ProcessCommand::new("infocmp").arg(term).output().ok()?;
    Some(output.status.success())
}

pub(super) fn run_keymap_doctor(as_json: bool) -> Result<u8> {
    let config = match BmuxConfig::load() {
        Ok(config) => config,
        Err(error) => {
            switchy_process::println!(
                "bmux keymap doctor warning: failed to load config ({error}); using defaults"
            );
            BmuxConfig::default()
        }
    };
    run_keymap_doctor_with_config(as_json, &config, None)
}

pub(super) fn run_keymap_doctor_selected(
    as_json: bool,
    state: &super::plugin_runtime::RuntimeCommandState,
) -> Result<u8> {
    run_keymap_doctor_with_config(as_json, &state.config, Some(&state.registry))
}

fn run_keymap_doctor_with_config(
    as_json: bool,
    config: &BmuxConfig,
    registry: Option<&bmux_plugin::PluginRegistry>,
) -> Result<u8> {
    let bindings =
        normalize_attach_keybinding_sets(merged_keybindings_from_registry(config, registry));
    let resolved_timeout = config
        .keybindings
        .resolve_timeout()
        .map_err(bmux_error::Error::msg)
        .context("failed resolving keymap timeout")?;
    // The keymap an attachment uses, so that what is listed works.
    let keymap =
        try_attach_keymap_from_bindings(config, &bindings).context("failed to compile keymap")?;

    let report = keymap.doctor_report();
    let attach_effective = effective_attach_keybindings(&keymap);

    if as_json {
        let payload = serde_json::json!({
            "prefix": config.keybindings.prefix,
            "timeout_ms": config.keybindings.timeout_ms,
            "timeout_profile": config.keybindings.timeout_profile,
            "timeout_profiles": config.keybindings.merged_timeout_profiles(),
            "resolved_timeout": match &resolved_timeout {
                ResolvedTimeout::Indefinite => serde_json::json!({
                    "mode": "indefinite"
                }),
                ResolvedTimeout::Exact(ms) => serde_json::json!({
                    "mode": "exact",
                    "ms": ms,
                }),
                ResolvedTimeout::Profile { name, ms } => serde_json::json!({
                    "mode": "profile",
                    "name": name,
                    "ms": ms,
                }),
            },
            "global": report
                .global
                .iter()
                .map(|binding| serde_json::json!({
                    "chord": binding.chord,
                    "action": binding.action,
                }))
                .collect::<Vec<_>>(),
            "runtime": report
                .runtime
                .iter()
                .map(|binding| serde_json::json!({
                    "chord": binding.chord,
                    "action": binding.action,
                }))
                .collect::<Vec<_>>(),
            "modes": report
                .modes
                .iter()
                .map(|(mode_id, bindings)| (mode_id.clone(), bindings
                    .iter()
                    .map(|binding| serde_json::json!({
                        "chord": binding.chord,
                        "action": binding.action,
                    }))
                    .collect::<serde_json::Value>()))
                .collect::<serde_json::Map<_, _>>(),
            "overlaps": report.overlaps,
            "kitty_only": report.kitty_only,
            "attach_effective": attach_effective
                .iter()
                .map(|entry| serde_json::json!({
                    "scope": entry.scope,
                    "chord": entry.chord,
                    "action": entry.action_name,
                }))
                .collect::<Vec<_>>(),
        });
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .context("failed to encode keymap doctor json")?
        );
        return Ok(0);
    }

    switchy_process::println!("bmux keymap doctor");
    switchy_process::println!(
        "prefix: {}",
        match config.keybindings.prefix.trim() {
            "" => "(off)",
            prefix => prefix,
        }
    );
    switchy_process::println!("timeout: {}", describe_timeout(&resolved_timeout));
    for line in keymap.doctor_lines() {
        switchy_process::println!("{line}");
    }

    switchy_process::println!("attach_effective:");
    for entry in attach_effective {
        switchy_process::println!(
            "  [{}] {} -> {}",
            entry.scope,
            entry.chord,
            entry.action_name
        );
    }

    Ok(0)
}

pub(super) fn run_keymap_explain(key: &str, mode: Option<&str>, as_json: bool) -> Result<u8> {
    let config = BmuxConfig::load().map_err(|error| bmux_error::err!("{error}"))?;
    let explained = explain_key(&config, &filtered_attach_keybindings(&config), key, mode)?;
    let KeyExplanation {
        canonical,
        mode: requested_mode,
        global_action,
        mode_action,
        runtime_action,
        prefix_use,
    } = &explained;
    let selected = explained.selected();

    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "input": key,
                "canonical": canonical,
                "mode": requested_mode,
                "global_action": global_action,
                "mode_action": mode_action,
                "runtime_action": runtime_action,
                "prefix_use": prefix_use,
                "selected": selected.map(|(source, action)| serde_json::json!({
                    "source": source,
                    "action": action,
                })),
            }))
            .context("failed to encode keymap explain json")?
        );
        return Ok(0);
    }

    switchy_process::println!("input: {key}");
    switchy_process::println!("canonical: {canonical}");
    switchy_process::println!("mode: {requested_mode}");
    if let Some(action) = global_action {
        switchy_process::println!("global match: {action}");
    }
    if let Some(action) = mode_action {
        switchy_process::println!("mode match: {action}");
    }
    if let Some(action) = runtime_action {
        switchy_process::println!("runtime match: {action}");
    }
    match selected {
        Some((source, action)) => switchy_process::println!("effective: {action} ({source})"),
        None => switchy_process::println!("effective: {}", prefix_use.unwrap_or("<unbound>")),
    }

    Ok(0)
}

/// What a key chord does in one mode. At most one of the actions is set: the one that runs.
#[derive(Debug, Default)]
struct KeyExplanation {
    canonical: String,
    mode: String,
    global_action: Option<String>,
    /// Bound by the mode itself.
    mode_action: Option<String>,
    /// From the runtime table, after the prefix or in mode `normal`.
    runtime_action: Option<String>,
    prefix_use: Option<&'static str>,
}

impl KeyExplanation {
    fn selected(&self) -> Option<(&'static str, &str)> {
        [
            ("global", &self.global_action),
            ("mode", &self.mode_action),
            ("runtime", &self.runtime_action),
        ]
        .into_iter()
        .find_map(|(source, action)| Some((source, action.as_deref()?)))
    }
}

/// Look `key` up in the keymap an attachment uses.
fn explain_key(
    config: &BmuxConfig,
    bindings: &KeybindingProposals,
    key: &str,
    mode: Option<&str>,
) -> Result<KeyExplanation> {
    let keymap =
        try_attach_keymap_from_bindings(config, bindings).context("failed to compile keymap")?;
    let mode = mode.unwrap_or(&config.keybindings.initial_mode).to_owned();
    let mut explained = KeyExplanation {
        canonical: canonical_chord_key(key),
        ..KeyExplanation::default()
    };
    if let Some((scope, binding)) = keymap
        .bindings_in_mode(&mode)
        .into_iter()
        .find(|(_, binding)| crate::input::chord_to_string(&binding.chord) == explained.canonical)
    {
        let action = Some(bmux_keybind::action_to_config_name(&binding.action));
        let own = || {
            config.keybindings.mode_config(&mode).is_some_and(|mode| {
                mode.bindings.iter().any(|(chord, action)| {
                    canonical_chord_key(chord) == explained.canonical
                        && crate::input::parse_runtime_action_name(action)
                            .is_ok_and(|action| action == binding.action)
                })
            })
        };
        if scope == "global" {
            explained.global_action = action;
        } else if own() {
            explained.mode_action = action;
        } else {
            explained.runtime_action = action;
        }
    } else if let Ok(strokes) = crate::input::parse_key_chord(key) {
        explained.prefix_use = if keymap.is_doubled_prefix(&mode, &strokes) {
            Some("sends the prefix key to the pane")
        } else if keymap
            .mode_prefix(&mode)
            .is_some_and(|prefix| strokes == [prefix])
        {
            Some("the prefix: the next key runs a command")
        } else {
            None
        };
    }
    explained.mode = mode;
    Ok(explained)
}

#[cfg(test)]
mod tests {
    #[test]
    fn selected_trace_and_keymap_use_supplied_roots_and_registry() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let paths = ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let file = paths.protocol_trace_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            serde_json::to_vec(&super::ProtocolTraceFile {
                dropped: 19,
                events: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();
        let trace = super::load_protocol_trace_at(&file, 50).unwrap();
        assert_eq!(trace.dropped, 19);
        let mut config = BmuxConfig::default();
        config
            .keybindings
            .runtime
            .insert("ctrl+x".into(), "selected-action".into());
        let registry = bmux_plugin::PluginRegistry::new();
        let (runtime, _, _) = super::merged_keybindings_from_registry(&config, Some(&registry));
        assert_eq!(
            runtime.get("ctrl+x").map(String::as_str),
            Some("selected-action")
        );
    }

    #[allow(clippy::wildcard_imports)]
    use super::*;

    #[test]
    fn a_plugins_global_key_gives_way_to_a_key_the_user_bound_in_a_mode() {
        let mut config = BmuxConfig::default();
        let insert = config.keybindings.modes.get_mut("insert").unwrap();
        insert
            .bindings
            .insert("alt+ctrl+f".into(), "new_tab".into());
        let kept = insert.bindings.keys().find(|key| *key != "alt+ctrl+f");
        let kept = crate::input::canonical_chord_key(kept.map_or("ctrl+alt+n", String::as_str));
        let proposed = ["ctrl+alt+f", "ctrl+alt+e", &kept]
            .map(|chord| (chord.to_string(), "plugin:example:command".to_string()));
        let proposals = (
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::from(proposed),
            std::collections::BTreeMap::new(),
        );
        let (_, global, _) = merged_keybindings_with_proposals(&config, proposals);
        let is_proposed = |chord: &str| {
            global.get(&crate::input::canonical_chord_key(chord))
                == Some(&"plugin:example:command".to_string())
        };
        assert!(!is_proposed("ctrl+alt+f"));
        assert!(is_proposed("ctrl+alt+e"));
        // What a mode binds by default is not the user's.
        assert!(is_proposed(&kept));
    }

    /// An isolated attach scans its own plugin roots, never the process's
    /// default ones.
    #[test]
    fn plugin_keybinding_proposals_scan_the_supplied_roots() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let paths = ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let plugin_dir = paths.plugins_dir().join("isolated-keys");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("isolated-keys.dylib"), []).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.toml"),
            "id = \"example.isolated_keys\"\nname = \"Isolated keys\"\nversion = \"0.1.0\"\n\
             entry = \"isolated-keys.dylib\"\n\n[keybindings.runtime]\n\
             \"ctrl+alt+z\" = \"plugin:example.isolated_keys:noop\"\n",
        )
        .unwrap();
        let mut config = BmuxConfig::default();
        config
            .plugins
            .enabled
            .push("example.isolated_keys".to_string());

        let (runtime, _, _) = plugin_keybinding_proposals(&config, &paths);
        assert_eq!(
            runtime.get("ctrl+alt+z").map(String::as_str),
            Some("plugin:example.isolated_keys:noop"),
            "proposals from the supplied plugin root: {runtime:?}"
        );
    }

    fn explained(config: &BmuxConfig, key: &str, mode: Option<&str>) -> Option<String> {
        let none = std::collections::BTreeMap::new;
        let proposals = (
            std::collections::BTreeMap::from([("n".to_owned(), "plugin:a.b:next".to_owned())]),
            none(),
            none(),
        );
        let bindings =
            normalize_attach_keybinding_sets(merged_keybindings_with_proposals(config, proposals));
        let explained = explain_key(config, &bindings, key, mode).unwrap();
        explained
            .selected()
            .map(|(source, action)| format!("{source}: {action}"))
            .or_else(|| explained.prefix_use.map(str::to_owned))
    }

    #[test]
    fn explain_says_what_a_key_does_in_an_attachment() {
        let mut config = BmuxConfig::default();
        let in_insert = |config: &BmuxConfig, key| explained(config, key, None);
        assert_eq!(
            in_insert(&config, "ctrl+a d").as_deref(),
            Some("runtime: detach")
        );
        assert_eq!(
            in_insert(&config, "ctrl+a n").as_deref(),
            Some("runtime: plugin:a.b:next")
        );
        assert_eq!(in_insert(&config, "d"), None);
        assert!(in_insert(&config, "ctrl+a").unwrap().contains("the prefix"));
        assert!(
            in_insert(&config, "ctrl+a ctrl+a")
                .unwrap()
                .contains("to the pane")
        );
        assert_eq!(
            explained(&config, "n", Some("normal")).as_deref(),
            Some("runtime: plugin:a.b:next")
        );
        assert_eq!(
            explained(&config, "d", Some("normal")).as_deref(),
            Some("mode: detach")
        );

        config.keybindings.prefix.clear();
        for key in ["ctrl+a", "ctrl+a d", "ctrl+a ctrl+a"] {
            assert_eq!(in_insert(&config, key), None, "{key}");
        }
    }

    /// `ctrl+s` is a default global key: as the prefix it is the prefix, unless the
    /// configuration binds it to something of its own.
    #[test]
    fn defaults_give_way_to_the_prefix_key() {
        let mut config = BmuxConfig::default();
        config.keybindings.prefix = "ctrl+s".to_owned();
        assert_eq!(
            explained(&config, "ctrl+s d", None).as_deref(),
            Some("runtime: detach")
        );
        assert!(
            explained(&config, "ctrl+s", None)
                .unwrap()
                .contains("the prefix")
        );
        config
            .keybindings
            .global
            .insert("ctrl+s".to_owned(), "show_help".to_owned());
        assert_eq!(
            explained(&config, "ctrl+s", None).as_deref(),
            Some("global: show_help")
        );
        assert_eq!(explained(&config, "ctrl+s d", None), None);
    }

    #[test]
    fn bracketed_paste_status_reports_build_and_config_capability() {
        let (disabled_status, available, disabled_effective) = bracketed_paste_status(false);
        assert!(!disabled_effective);
        assert_eq!(
            disabled_status,
            if available { "disabled" } else { "unavailable" }
        );

        let (enabled_status, enabled_available, enabled_effective) = bracketed_paste_status(true);
        assert_eq!(enabled_available, cfg!(feature = "bracketed-paste"));
        assert_eq!(enabled_effective, cfg!(feature = "bracketed-paste"));
        assert_eq!(
            enabled_status,
            if enabled_available {
                "enabled"
            } else {
                "unavailable"
            }
        );
    }

    #[test]
    fn pane_term_profile_mapping_is_stable() {
        assert_eq!(
            profile_for_term("bmux-256color"),
            TerminalProfile::Bmux256Color
        );
        assert_eq!(
            profile_for_term("screen-256color"),
            TerminalProfile::Screen256Color
        );
        assert_eq!(
            profile_for_term("tmux-256color"),
            TerminalProfile::Screen256Color
        );
        assert_eq!(
            profile_for_term("xterm-256color"),
            TerminalProfile::Xterm256Color
        );
        assert_eq!(profile_for_term("xterm"), TerminalProfile::Xterm256Color);
        assert_eq!(
            profile_for_term("xterm-direct"),
            TerminalProfile::Xterm256Color
        );
        assert_eq!(
            profile_for_term("weird-term"),
            TerminalProfile::Conservative
        );
    }

    #[test]
    fn pane_term_falls_back_to_xterm_then_screen() {
        let resolved = resolve_pane_term_with_checker("bmux-256color", |term| match term {
            "xterm-256color" | "screen-256color" => Some(true),
            _ => Some(false),
        });

        assert_eq!(resolved.pane_term, "xterm-256color");
        assert_eq!(resolved.profile, TerminalProfile::Xterm256Color);
    }

    #[test]
    fn pane_term_uses_screen_when_xterm_unavailable() {
        let resolved = resolve_pane_term_with_checker("bmux-256color", |term| match term {
            "screen-256color" => Some(true),
            _ => Some(false),
        });

        assert_eq!(resolved.pane_term, "screen-256color");
        assert_eq!(resolved.profile, TerminalProfile::Screen256Color);
    }

    #[test]
    fn pane_term_keeps_configured_when_no_fallback_available() {
        let resolved = resolve_pane_term_with_checker("bmux-256color", |_term| Some(false));

        assert_eq!(resolved.pane_term, "bmux-256color");
        assert!(
            resolved
                .warnings
                .iter()
                .any(|w| w.contains("no fallback available"))
        );
    }

    #[test]
    fn protocol_profile_mapping_is_stable() {
        assert_eq!(
            protocol_profile_for_terminal_profile(TerminalProfile::Bmux256Color),
            ProtocolProfile::Bmux
        );
        assert_eq!(
            protocol_profile_for_terminal_profile(TerminalProfile::Xterm256Color),
            ProtocolProfile::Xterm
        );
        assert_eq!(
            protocol_profile_for_terminal_profile(TerminalProfile::Screen256Color),
            ProtocolProfile::Screen
        );
        assert_eq!(
            protocol_profile_for_terminal_profile(TerminalProfile::Conservative),
            ProtocolProfile::Conservative
        );
    }

    /// The scroll bindings an attachment uses with `source` as its configuration.
    fn scroll_bindings(source: &str) -> std::collections::BTreeMap<String, String> {
        let config: bmux_config::BmuxConfig = bmux_toml::from_str(source).unwrap();
        let none = std::collections::BTreeMap::new;
        super::merged_keybindings_with_proposals(&config, (none(), none(), none())).2
    }

    #[test]
    fn default_scroll_keys_give_way_to_chords_that_start_with_them() {
        let defaults = scroll_bindings("");
        assert_eq!(defaults["ctrl+f"], "scroll_down_page");

        let prefixed = "[keybindings.modes.insert]\npassthrough = true\n\
            [keybindings.modes.insert.bindings]\n\"ctrl+f n\" = \"detach\"\n";
        let given_way = scroll_bindings(prefixed);
        let mut others = defaults.clone();
        others.remove("ctrl+f");
        assert_eq!(given_way, others);

        for own in ["scroll_down_page", "scroll_up_line"] {
            let own = format!("{prefixed}[keybindings.scroll]\n\"ctrl+f\" = \"{own}\"\n");
            assert!(scroll_bindings(&own).contains_key("ctrl+f"), "{own}");
        }

        let global = scroll_bindings("[keybindings.global]\n\"ctrl+u x\" = \"detach\"\n");
        assert!(!global.contains_key("ctrl+u"));

        // One key that opens a mode of commands, as a prefix does (the `tmux_compat` profile).
        let mode = scroll_bindings(
            "[keybindings.modes.insert]\npassthrough = true\n\
             [keybindings.modes.insert.bindings]\n\
             \"ctrl+b\" = \"enter_mode insert\"\nescape = \"enter_mode insert\"\n",
        );
        assert!(!mode.contains_key("ctrl+b"));
        let mut others = defaults.clone();
        others.remove("ctrl+b");
        assert_eq!(mode, others);

        // The keys of a mode that types nothing do not disable scrolling.
        assert_eq!(
            scroll_bindings(
                "[keybindings]\ninitial_mode = \"normal\"\n\
                 [keybindings.modes.normal.bindings]\nj = \"detach\"\n"
            ),
            defaults
        );
    }
}
