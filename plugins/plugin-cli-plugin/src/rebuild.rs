use crate::suggest::suggest_top_matches;
use crate::{
    BaseSelector, BuildProfile, BundledPlugin, DiffRangeMode, ExecutionMode, OutputMode,
    RebuildMode, RebuildOptions, RebuildSelectionReport, RebuildTargetSelection, WorkspaceFlag,
    dir_name_to_crate_name, entry_to_crate_name, plugin_roots,
};
use bmux_plugin_sdk::{EXIT_OK, NativeCommandContext};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command as ProcessCommand;

pub fn run_rebuild_command(context: &NativeCommandContext) -> Result<i32, String> {
    let options = parse_rebuild_options(&context.arguments)?;
    let resolved_base_ref = resolve_changed_base_ref(&options)?;
    let metadata = cargo_metadata()?;
    let workspace_plugin_crates = workspace_plugin_implementation_crates(&metadata);
    let mut bundled_plugins = discover_bundled_plugins(context)?;
    add_workspace_source_plugins(&mut bundled_plugins, &metadata)?;
    let selector_index = build_selector_index(&bundled_plugins, &workspace_plugin_crates);

    if matches!(options.mode, RebuildMode::List) {
        emit_rebuild_selection_report(&options, resolved_base_ref, Vec::new())?;
        print_discovered_plugins(&bundled_plugins, &workspace_plugin_crates);
        return Ok(EXIT_OK);
    }

    let targets = select_rebuild_targets(&options, resolved_base_ref.as_deref(), &selector_index)?;

    if targets.is_empty() {
        if matches!(options.mode, RebuildMode::Changed) {
            return Err("no changed workspace plugin crates were detected".to_string());
        }
        return Err(
            "no plugin crates selected to build; provide one or more selectors".to_string(),
        );
    }

    validate_selected_targets(&targets, &selector_index.workspace_crates)?;

    emit_rebuild_selection_report(&options, resolved_base_ref, targets.clone())?;

    if matches!(options.execution_mode, ExecutionMode::DryRun) {
        switchy_process::println!("dry-run enabled; skipping cargo build execution");
        return Ok(EXIT_OK);
    }

    switchy_process::println!(
        "building plugin crates ({}): {}",
        if matches!(options.profile, BuildProfile::Release) {
            "release"
        } else {
            "debug"
        },
        targets.join(" ")
    );

    execute_rebuild_build(options.profile, &targets, &metadata)?;

    Ok(EXIT_OK)
}

struct SelectorIndex {
    by_plugin_id: BTreeMap<String, String>,
    by_short_name: BTreeMap<String, String>,
    workspace_crates: BTreeSet<String>,
    known_ids: Vec<String>,
    known_short: Vec<String>,
    known_crates: Vec<String>,
    suggestions: Vec<String>,
}

fn build_selector_index(bundled: &[BundledPlugin], workspace_crates: &[String]) -> SelectorIndex {
    let mut by_plugin_id = BTreeMap::new();
    let mut by_short_name = BTreeMap::new();
    let mut known_ids = Vec::new();
    let mut known_short = Vec::new();

    for entry in bundled {
        by_plugin_id
            .entry(entry.plugin_id.clone())
            .or_insert_with(|| entry.crate_name.clone());
        by_short_name
            .entry(entry.short_name.clone())
            .or_insert_with(|| entry.crate_name.clone());
        known_ids.push(entry.plugin_id.clone());
        known_short.push(entry.short_name.clone());
    }
    known_ids.sort();
    known_ids.dedup();
    known_short.sort();
    known_short.dedup();

    let workspace_crates = workspace_crates.iter().cloned().collect::<BTreeSet<_>>();
    let known_crates = workspace_crates.iter().cloned().collect::<Vec<_>>();

    let mut suggestions = BTreeSet::new();
    suggestions.extend(known_ids.iter().cloned());
    suggestions.extend(known_short.iter().cloned());
    suggestions.extend(known_crates.iter().cloned());

    SelectorIndex {
        by_plugin_id,
        by_short_name,
        workspace_crates,
        known_ids,
        known_short,
        known_crates,
        suggestions: suggestions.into_iter().collect(),
    }
}

fn emit_rebuild_selection_report(
    options: &RebuildOptions,
    base_ref: Option<String>,
    targets: Vec<String>,
) -> Result<(), String> {
    let selected_by = build_rebuild_target_selection(options, &targets);
    let report = RebuildSelectionReport {
        profile: rebuild_profile_name(options.profile),
        base_ref,
        selected_targets: targets,
        selected_by,
        mode: rebuild_mode_name(options),
    };
    if matches!(options.output_mode, OutputMode::Json) {
        let output = serde_json::to_string_pretty(&report)
            .map_err(|error| format!("failed encoding rebuild json: {error}"))?;
        switchy_process::println!("{output}");
    } else {
        print_rebuild_selection_text(&report);
    }
    Ok(())
}

pub fn build_rebuild_target_selection(
    options: &RebuildOptions,
    targets: &[String],
) -> Vec<RebuildTargetSelection> {
    targets
        .iter()
        .map(|crate_name| {
            let reason = if !options.selectors.is_empty() {
                "selector"
            } else if matches!(options.mode, RebuildMode::Changed) {
                "changed"
            } else {
                "workspace-default"
            };
            RebuildTargetSelection {
                crate_name: crate_name.clone(),
                reason: reason.to_string(),
            }
        })
        .collect::<Vec<_>>()
}

fn print_rebuild_selection_text(report: &RebuildSelectionReport) {
    switchy_process::println!(
        "rebuild selection: mode={} profile={} targets={}",
        report.mode,
        report.profile,
        report.selected_targets.len()
    );
    if let Some(base_ref) = &report.base_ref {
        switchy_process::println!("base ref: {base_ref}");
    }
    if report.selected_by.is_empty() {
        switchy_process::println!("selected by: (none)");
        return;
    }
    switchy_process::println!("selected by:");
    for entry in &report.selected_by {
        switchy_process::println!("- {} ({})", entry.crate_name, entry.reason);
    }
}

fn validate_selected_targets(
    targets: &[String],
    workspace_plugin_crates: &BTreeSet<String>,
) -> Result<(), String> {
    for crate_name in targets {
        if !workspace_plugin_crates.contains(crate_name) {
            return Err(format!(
                "selected crate '{crate_name}' is not a workspace plugin cdylib crate"
            ));
        }
    }
    Ok(())
}

fn execute_rebuild_build(
    profile: BuildProfile,
    targets: &[String],
    metadata: &serde_json::Value,
) -> Result<(), String> {
    let workspace = metadata
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .ok_or("cargo metadata omitted workspace_root")?;
    let target_directory = metadata
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or("cargo metadata omitted target_directory")?;
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or("cargo metadata omitted packages")?;
    let script = Path::new(workspace).join("scripts/package-plugin.py");
    let packaging_root = Path::new(target_directory).join("plugin-packaging");
    // Dylib builds set `--cfg bmux_plugin_dylib` for every crate, so they get
    // their own directory instead of thrashing the workspace's.
    let dylib_target = Path::new(target_directory).join("plugin-dylib");
    for crate_name in targets {
        let package = packages
            .iter()
            .find(|package| package["name"].as_str() == Some(crate_name.as_str()))
            .ok_or_else(|| format!("selected package disappeared: {crate_name}"))?;
        let manifest = package["manifest_path"]
            .as_str()
            .ok_or_else(|| format!("package has no manifest path: {crate_name}"))?;
        for role in declared_component_roles(Path::new(manifest), crate_name)? {
            // `plugin!` exports the entry; the crate is built directly,
            // linking the SDK its own dependency graph resolves.
            if !declares_role_feature(package, role) {
                return Err(format!(
                    "{crate_name} cannot be packaged as a {role}: declare the `dynamic-{role}` feature and define the plugin with `plugin!`"
                ));
            }
            let output = packaging_root.join(crate_name).join(role);
            let mut command = ProcessCommand::new("python3");
            command
                .arg(&script)
                .arg("--implementation-manifest")
                .arg(manifest)
                .arg("--output")
                .arg(output)
                .arg("--component")
                .arg(role)
                .arg("--build")
                .arg("--cargo-target-dir")
                .arg(&dylib_target);
            if matches!(profile, BuildProfile::Release) {
                command.arg("--release");
            }
            let status = command.status().map_err(|error| {
                format!("failed running shared plugin packager for {crate_name} ({role}): {error}")
            })?;
            if !status.success() {
                return Err(format!(
                    "shared plugin packaging failed for {crate_name} ({role}); implementations must expose export-free plugin_definition()"
                ));
            }
        }
    }
    Ok(())
}

/// Whether the crate declares the `dynamic-<role>` feature `plugin!` needs
/// to export its dylib entry for `role`.
fn declares_role_feature(package: &serde_json::Value, role: &str) -> bool {
    package
        .get("features")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|features| features.contains_key(&format!("dynamic-{role}")))
}

/// Every component the implementation's BPDL `component` declares; each is
/// packaged separately because a packaged artifact carries exactly one role.
fn declared_component_roles(
    cargo_manifest: &Path,
    crate_name: &str,
) -> Result<Vec<&'static str>, String> {
    let crate_dir = cargo_manifest
        .parent()
        .ok_or_else(|| format!("package manifest has no directory: {crate_name}"))?;
    let package = bmux_plugin_schema::workspace::implementation_package(crate_dir)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "{crate_name} implements no BPDL package with a `component` declaration (in its own bpdl/ or its -api crate's)"
            )
        })?;
    let component = package.surface.component.unwrap_or_default();
    if component.roles.is_empty() {
        return Ok(vec!["backend"]);
    }
    Ok(component.roles.iter().map(|role| role.as_str()).collect())
}

/// Workspace plugin crates are selectable by the plugin id and directory
/// name of the BPDL package they implement, even before any is installed.
fn add_workspace_source_plugins(
    plugins: &mut Vec<BundledPlugin>,
    metadata: &serde_json::Value,
) -> Result<(), String> {
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten();
    let crates = workspace_plugin_implementation_crates(metadata);
    for package in packages {
        let (Some(name), Some(manifest)) = (
            package.get("name").and_then(serde_json::Value::as_str),
            package
                .get("manifest_path")
                .and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        if !crates.iter().any(|candidate| candidate == name) {
            continue;
        }
        let Some(dir) = Path::new(manifest).parent() else {
            continue;
        };
        let Some(implemented) = bmux_plugin_schema::workspace::implementation_package(dir)
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        if plugins
            .iter()
            .any(|plugin| plugin.plugin_id == implemented.id)
        {
            continue;
        }
        let Some(short_name) = dir.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        plugins.push(BundledPlugin {
            plugin_id: implemented.id,
            short_name: short_name.to_string(),
            crate_name: name.to_string(),
        });
    }
    plugins.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    Ok(())
}

fn rebuild_profile_name(profile: BuildProfile) -> String {
    if matches!(profile, BuildProfile::Release) {
        "release".to_string()
    } else {
        "debug".to_string()
    }
}

fn rebuild_mode_name(options: &RebuildOptions) -> String {
    if options.selectors.is_empty() {
        match options.mode {
            RebuildMode::List => "list".to_string(),
            RebuildMode::Changed => "changed".to_string(),
            RebuildMode::AllWorkspace => "all-workspace".to_string(),
        }
    } else {
        "selectors".to_string()
    }
}

fn select_rebuild_targets(
    options: &RebuildOptions,
    base_ref: Option<&str>,
    selector_index: &SelectorIndex,
) -> Result<Vec<String>, String> {
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add_target = |crate_name: &str| {
        if seen.insert(crate_name.to_string()) {
            targets.push(crate_name.to_string());
        }
    };

    if !options.selectors.is_empty() {
        for selector in &options.selectors {
            let resolved = resolve_selector(selector, selector_index)?;
            add_target(&resolved);
        }
        return Ok(targets);
    }

    match options.mode {
        RebuildMode::Changed => {
            for crate_name in
                changed_workspace_plugin_crates(base_ref, options.diff_range_mode, selector_index)?
            {
                add_target(&crate_name);
            }
        }
        RebuildMode::AllWorkspace | RebuildMode::List => {
            if matches!(options.workspace_flag, WorkspaceFlag::ExplicitAll) {
                switchy_process::println!("--all-workspace-plugins is now the default behavior");
            }
            for crate_name in &selector_index.known_crates {
                add_target(crate_name);
            }
        }
    }

    Ok(targets)
}

fn changed_workspace_plugin_crates(
    base_ref: Option<&str>,
    diff_range_mode: DiffRangeMode,
    selector_index: &SelectorIndex,
) -> Result<Vec<String>, String> {
    let changed_paths = collect_changed_paths(base_ref, diff_range_mode)?;
    let mut selected = BTreeSet::new();

    if changed_paths.iter().any(|path| {
        path.starts_with("packages/plugin/") || path.starts_with("packages/plugin-sdk/")
    }) {
        return Ok(selector_index.known_crates.clone());
    }

    for path in changed_paths {
        let mut segments = path.split('/');
        if segments.next() != Some("plugins") {
            continue;
        }
        let Some(short_name) = segments.next() else {
            continue;
        };
        if let Some(crate_name) = selector_index.by_short_name.get(short_name)
            && selector_index.workspace_crates.contains(crate_name)
        {
            selected.insert(crate_name.clone());
            continue;
        }
        let derived = dir_name_to_crate_name(short_name);
        if selector_index.workspace_crates.contains(&derived) {
            selected.insert(derived);
        }
    }

    Ok(selected.into_iter().collect())
}

fn collect_changed_paths(
    base_ref: Option<&str>,
    diff_range_mode: DiffRangeMode,
) -> Result<Vec<String>, String> {
    let mut changed = BTreeSet::new();

    let mut command_sets = Vec::new();
    if let Some(base_ref) = base_ref {
        let range_sep = if matches!(diff_range_mode, DiffRangeMode::MergeBase) {
            "..."
        } else {
            ".."
        };
        command_sets.push(vec![
            "diff".to_string(),
            "--name-only".to_string(),
            "--relative".to_string(),
            format!("{base_ref}{range_sep}HEAD"),
        ]);
    } else {
        command_sets.push(vec![
            "diff".to_string(),
            "--name-only".to_string(),
            "--relative".to_string(),
            "HEAD".to_string(),
        ]);
    }
    command_sets.push(vec![
        "diff".to_string(),
        "--name-only".to_string(),
        "--relative".to_string(),
        "--cached".to_string(),
    ]);
    command_sets.push(vec![
        "ls-files".to_string(),
        "--others".to_string(),
        "--exclude-standard".to_string(),
    ]);

    for args in command_sets {
        let output = ProcessCommand::new("git")
            .args(&args)
            .output()
            .map_err(|error| format!("failed executing 'git {}': {error}", args.join(" ")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "'git {}' failed: {}",
                args.join(" "),
                stderr.trim()
            ));
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                changed.insert(trimmed.to_string());
            }
        }
    }

    Ok(changed.into_iter().collect())
}

fn resolve_changed_base_ref(options: &RebuildOptions) -> Result<Option<String>, String> {
    match &options.base_selector {
        BaseSelector::Explicit(base_ref) => Ok(Some(base_ref.clone())),
        BaseSelector::None => Ok(None),
        BaseSelector::AgainstMaster => {
            if git_ref_exists("origin/master")? {
                Ok(Some("origin/master".to_string()))
            } else {
                Err(
                    "--against-master requested but origin/master does not exist locally"
                        .to_string(),
                )
            }
        }
    }
}

fn git_ref_exists(reference: &str) -> Result<bool, String> {
    let output = ProcessCommand::new("git")
        .args(["rev-parse", "--verify", "--quiet", reference])
        .output()
        .map_err(|error| format!("failed executing git rev-parse for '{reference}': {error}"))?;
    Ok(output.status.success())
}

fn discover_bundled_plugins(context: &NativeCommandContext) -> Result<Vec<BundledPlugin>, String> {
    let mut discovered = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for root in plugin_roots(context) {
        let Ok(report) = bmux_plugin::discover_plugin_manifests(&root) else {
            continue;
        };
        for manifest_path in report.manifest_paths {
            let manifest = bmux_plugin::PluginManifest::from_path(&manifest_path)
                .map_err(|error| format!("failed parsing {}: {error}", manifest_path.display()))?;
            if !seen_ids.insert(manifest.id.as_str().to_string()) {
                continue;
            }

            let short_name = manifest_path
                .parent()
                .and_then(Path::file_name)
                .and_then(|value| value.to_str())
                .ok_or_else(|| {
                    format!(
                        "invalid plugin path for manifest {}",
                        manifest_path.display()
                    )
                })?
                .to_string();
            let crate_name = manifest
                .entry
                .as_ref()
                .and_then(|e| entry_to_crate_name(e))
                .unwrap_or_else(|| dir_name_to_crate_name(&short_name));

            discovered.push(BundledPlugin {
                plugin_id: manifest.id.as_str().to_string(),
                short_name,
                crate_name,
            });
        }
    }

    discovered.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    Ok(discovered)
}

fn print_discovered_plugins(bundled: &[BundledPlugin], workspace_crates: &[String]) {
    switchy_process::println!("bundled plugins:");
    if bundled.is_empty() {
        switchy_process::println!("  (none discovered)");
    } else {
        for entry in bundled {
            switchy_process::println!(
                "  - {} short={} crate={}",
                entry.plugin_id,
                entry.short_name,
                entry.crate_name
            );
        }
    }

    switchy_process::println!("workspace plugin crates:");
    if workspace_crates.is_empty() {
        switchy_process::println!("  (none)");
    } else {
        for crate_name in workspace_crates {
            switchy_process::println!("  - {crate_name}");
        }
    }
}

fn resolve_selector(selector: &str, selector_index: &SelectorIndex) -> Result<String, String> {
    if selector_index.workspace_crates.contains(selector) {
        return Ok(selector.to_string());
    }
    if let Some(crate_name) = selector_index.by_plugin_id.get(selector) {
        return Ok(crate_name.clone());
    }
    if let Some(crate_name) = selector_index.by_short_name.get(selector) {
        return Ok(crate_name.clone());
    }

    let suggestions = suggest_top_matches(
        selector,
        selector_index.suggestions.iter().map(String::as_str),
        3,
    );

    let hint = if suggestions.is_empty() {
        String::new()
    } else {
        format!("\nHint: did you mean {}?", suggestions.join(", "))
    };

    Err(format!(
        "Problem: unknown plugin selector '{selector}'.\nWhy: selector did not match a bundled plugin id, short name, or workspace plugin crate.{hint}\nKnown bundled ids: {}\nKnown bundled short names: {}\nKnown workspace plugin crates: {}\nNext: run 'bmux plugin rebuild --list' to inspect selectable plugin targets.",
        selector_index.known_ids.join(", "),
        selector_index.known_short.join(", "),
        selector_index.known_crates.join(", "),
    ))
}

fn cargo_metadata() -> Result<serde_json::Value, String> {
    let output = ProcessCommand::new("cargo")
        .arg("metadata")
        .arg("--no-deps")
        .arg("--format-version")
        .arg("1")
        .output()
        .map_err(|error| {
            format!(
                "failed executing 'cargo metadata': {error}. If this environment cannot use cargo metadata, run direct cargo build commands for your plugin crates."
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "'cargo metadata' failed: {}. Run direct cargo build commands for your plugin crates if needed.",
            stderr.trim()
        ));
    }

    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("failed parsing cargo metadata json: {error}"))
}

fn workspace_plugin_implementation_crates(metadata: &serde_json::Value) -> Vec<String> {
    let mut crates = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|package| {
            let name = package.get("name")?.as_str()?.to_string();
            let manifest_path = package.get("manifest_path")?.as_str()?.to_string();
            if !manifest_path.contains("/plugins/") || !name.ends_with("_plugin") {
                return None;
            }
            // Implementations are rlibs; the packager builds their dylibs.
            Some(name)
        })
        .collect::<Vec<_>>();
    crates.sort();
    crates
}

pub fn parse_rebuild_options(arguments: &[String]) -> Result<RebuildOptions, String> {
    let mut options = RebuildOptions::default();
    let mut positional_mode = false;
    let mut saw_base = false;
    let mut saw_against_master = false;

    let mut index = 0_usize;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--" {
            positional_mode = true;
            index += 1;
            continue;
        }

        if !positional_mode {
            match argument.as_str() {
                "--release" => {
                    options.profile = BuildProfile::Release;
                    index += 1;
                    continue;
                }
                "--list" => {
                    options.mode = RebuildMode::List;
                    index += 1;
                    continue;
                }
                "--json" => {
                    options.output_mode = OutputMode::Json;
                    index += 1;
                    continue;
                }
                "--changed" => {
                    options.mode = RebuildMode::Changed;
                    index += 1;
                    continue;
                }
                "--merge-base" => {
                    options.diff_range_mode = DiffRangeMode::MergeBase;
                    index += 1;
                    continue;
                }
                "--dry-run" => {
                    options.execution_mode = ExecutionMode::DryRun;
                    index += 1;
                    continue;
                }
                "--against-master" => {
                    options.base_selector = BaseSelector::AgainstMaster;
                    saw_against_master = true;
                    index += 1;
                    continue;
                }
                "--all-workspace-plugins" => {
                    options.workspace_flag = WorkspaceFlag::ExplicitAll;
                    index += 1;
                    continue;
                }
                "--base" => {
                    let Some(base_ref) = arguments.get(index + 1) else {
                        return Err("--base requires a git ref argument".to_string());
                    };
                    options.base_selector = BaseSelector::Explicit(base_ref.clone());
                    saw_base = true;
                    index += 2;
                    continue;
                }
                value if value.starts_with("--base=") => {
                    let base_ref = value.trim_start_matches("--base=").trim();
                    if base_ref.is_empty() {
                        return Err("--base requires a non-empty git ref".to_string());
                    }
                    options.base_selector = BaseSelector::Explicit(base_ref.to_string());
                    saw_base = true;
                    index += 1;
                    continue;
                }
                value if value.starts_with('-') => {
                    return Err(format!("unknown option: {value}"));
                }
                _ => {}
            }
        }

        options.selectors.push(argument.clone());
        index += 1;
    }

    if saw_base && saw_against_master {
        return Err("--base and --against-master cannot be used together".to_string());
    }

    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::{
        build_rebuild_target_selection, build_selector_index, parse_rebuild_options,
        resolve_selector, workspace_plugin_implementation_crates,
    };
    use crate::{BaseSelector, BuildProfile, BundledPlugin, RebuildMode, RebuildOptions};

    #[test]
    fn discovery_includes_export_free_rlib_implementations_not_api_crates() {
        let metadata = serde_json::json!({"packages": [
            {"name": "bmux_example_plugin", "manifest_path": "/repo/plugins/example-plugin/Cargo.toml",
             "targets": [{"crate_types": ["rlib"]}]},
            {"name": "bmux_example_plugin_api", "manifest_path": "/repo/plugins/example-plugin-api/Cargo.toml",
             "targets": [{"crate_types": ["rlib"]}]},
            {"name": "bmux_not_a_plugin", "manifest_path": "/repo/packages/not-a-plugin/Cargo.toml"}
        ]});
        assert_eq!(
            workspace_plugin_implementation_crates(&metadata),
            vec!["bmux_example_plugin"]
        );
    }

    #[test]
    fn parse_rebuild_options_supports_base_and_against_master() {
        let options = parse_rebuild_options(&[
            "--changed".to_string(),
            "--base".to_string(),
            "origin/master".to_string(),
        ])
        .expect("options should parse");
        assert!(matches!(options.mode, RebuildMode::Changed));
        assert!(matches!(options.base_selector, BaseSelector::Explicit(_)));

        let against_master =
            parse_rebuild_options(&["--changed".to_string(), "--against-master".to_string()])
                .expect("against-master should parse");
        assert!(matches!(
            against_master.base_selector,
            BaseSelector::AgainstMaster
        ));
    }

    #[test]
    fn parse_rebuild_options_rejects_conflicting_base_modes() {
        let error = parse_rebuild_options(&[
            "--against-master".to_string(),
            "--base=origin/master".to_string(),
        ])
        .expect_err("conflicting modes should error");
        assert!(error.contains("cannot be used together"));
    }

    #[test]
    fn build_rebuild_target_selection_marks_selector_reason() {
        let options = RebuildOptions {
            profile: BuildProfile::Debug,
            selectors: vec!["bmux_tabs_plugin".to_string()],
            ..RebuildOptions::default()
        };
        let selected = build_rebuild_target_selection(
            &options,
            &[
                "bmux_tabs_plugin".to_string(),
                "bmux_permissions_plugin".to_string(),
            ],
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].crate_name, "bmux_tabs_plugin");
        assert_eq!(selected[1].crate_name, "bmux_permissions_plugin");
        assert_eq!(selected[0].reason, "selector");
        assert_eq!(selected[1].reason, "selector");
    }

    #[test]
    fn resolve_selector_error_is_actionable_and_includes_next_step() {
        let bundled = vec![BundledPlugin {
            plugin_id: "bmux.tabs".to_string(),
            short_name: "tabs-plugin".to_string(),
            crate_name: "bmux_tabs_plugin".to_string(),
        }];
        let workspace = vec!["bmux_tabs_plugin".to_string()];
        let selector_index = build_selector_index(&bundled, &workspace);
        let error = resolve_selector("windos", &selector_index).expect_err("selector should fail");
        assert!(error.contains("Problem:"));
        assert!(error.contains("Why:"));
        assert!(error.contains("Next: run 'bmux plugin rebuild --list'"));
    }

    #[test]
    fn resolve_selector_accepts_plugin_id_short_name_and_crate_name() {
        let bundled = vec![BundledPlugin {
            plugin_id: "bmux.tabs".to_string(),
            short_name: "tabs-plugin".to_string(),
            crate_name: "bmux_tabs_plugin".to_string(),
        }];
        let workspace = vec!["bmux_tabs_plugin".to_string()];
        let selector_index = build_selector_index(&bundled, &workspace);

        assert_eq!(
            resolve_selector("bmux.tabs", &selector_index).expect("id selector should work"),
            "bmux_tabs_plugin"
        );
        assert_eq!(
            resolve_selector("tabs-plugin", &selector_index)
                .expect("short name selector should work"),
            "bmux_tabs_plugin"
        );
        assert_eq!(
            resolve_selector("bmux_tabs_plugin", &selector_index)
                .expect("crate selector should work"),
            "bmux_tabs_plugin"
        );
    }
}
