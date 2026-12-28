use crate::diagnostics_cli::WatchOptions;
use bmux_config::ConfigPaths;
use bmux_error::{Context, Result};
use moosicbox_log_watch::{
    LogFilterCaseMode as InternalLogFilterCaseMode, LogFilterKind as InternalLogFilterKind,
};
use std::path::PathBuf;

#[cfg(test)]
pub use moosicbox_log_watch::{
    LogFilterCaseMode, LogFilterKind, LogFilterRule, compile_filter_regex, line_visible_in_watch,
    normalize_profile_name as normalize_logs_watch_profile,
    watch_filter_rule_to_state as logs_watch_filter_rule_to_state,
    watch_filter_state_to_rule as logs_watch_filter_state_to_rule,
};

/// What the names of the segments begin with: `bmux.log`, `bmux.1.log` and so
/// on. The one written to last is the one to watch.
const BMUX_LOG_FILE_PREFIX: &str = "bmux.";
const BMUX_WATCH_TITLE: &str = "bmux logs watch";

/// The log watcher reports boxable errors; keep their whole chain.
pub fn log_watch_error(
    error: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> bmux_error::Error {
    bmux_error::Error::from_boxed(error.into())
}

pub fn run_logs_watch(state_dir: &std::path::Path, options: WatchOptions) -> Result<u8> {
    moosicbox_log_watch::run_watch(moosicbox_log_watch::WatchRunConfig {
        title: BMUX_WATCH_TITLE.to_string(),
        source: None,
        input_format: moosicbox_log_watch::WatchInputFormat::PlainText,
        log_dir: active_log_watch_dir(),
        log_file_prefix: active_log_watch_prefix().to_string(),
        lines: options.lines,
        since: options.since,
        profile: options.profile,
        include: options.include,
        include_i: options.include_i,
        exclude: options.exclude,
        exclude_i: options.exclude_i,
        state_file: Some(logs_watch_state_file_path(state_dir)),
    })
    .map_err(log_watch_error)?;
    Ok(0)
}

pub fn run_logs_profiles_list(state_dir: &std::path::Path, as_json: bool) -> Result<u8> {
    let summaries = moosicbox_log_watch::profiles_list(&logs_watch_state_file_path(state_dir))
        .map_err(log_watch_error)?;

    if as_json {
        let payload = summaries
            .iter()
            .map(|summary| {
                serde_json::json!({
                    "name": summary.name,
                    "active": summary.active,
                    "filter_count": summary.filter_count,
                })
            })
            .collect::<Vec<_>>();
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .context("failed encoding logs profiles list json")?
        );
        return Ok(0);
    }

    for summary in summaries {
        let marker = if summary.active { "*" } else { " " };
        switchy_process::println!(
            "{marker} {} ({} filters)",
            summary.name,
            summary.filter_count
        );
    }
    Ok(0)
}

pub fn run_logs_profiles_show(
    state_dir: &std::path::Path,
    profile: Option<&str>,
    as_json: bool,
) -> Result<u8> {
    let details =
        moosicbox_log_watch::profile_show(&logs_watch_state_file_path(state_dir), profile)
            .map_err(log_watch_error)?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": details.name,
                "active": details.active,
                "quick_filter": details.quick_filter,
                "since": details.since,
                "lines": details.lines,
                "selected_filter_index": details.selected_filter_index,
                "filters": details.filters,
            }))
            .context("failed encoding logs profile json")?
        );
        return Ok(0);
    }

    switchy_process::println!("profile: {}", details.name);
    switchy_process::println!("active: {}", if details.active { "yes" } else { "no" });
    switchy_process::println!(
        "lines: {}",
        details
            .lines
            .map_or_else(|| "(default)".to_string(), |value| value.to_string())
    );
    switchy_process::println!("since: {}", details.since.as_deref().unwrap_or("(none)"));
    switchy_process::println!(
        "quick filter: {}",
        details.quick_filter.as_deref().unwrap_or("(none)")
    );
    switchy_process::println!("filters:");
    if details.filters.is_empty() {
        switchy_process::println!("  (none)");
    } else {
        for filter in &details.filters {
            let kind = match filter.kind {
                InternalLogFilterKind::Include => "include",
                InternalLogFilterKind::Exclude => "exclude",
            };
            let case = match filter.case_mode {
                InternalLogFilterCaseMode::Sensitive => "case-sensitive",
                InternalLogFilterCaseMode::Insensitive => "case-insensitive",
            };
            let enabled = if filter.enabled {
                "enabled"
            } else {
                "disabled"
            };
            switchy_process::println!("  - {kind} /{}/ ({case}, {enabled})", filter.pattern);
        }
    }
    Ok(0)
}

pub fn run_logs_profiles_delete(state_dir: &std::path::Path, profile: &str) -> Result<u8> {
    moosicbox_log_watch::profile_delete(&logs_watch_state_file_path(state_dir), profile)
        .map_err(log_watch_error)?;
    switchy_process::println!("deleted profile '{profile}'");
    Ok(0)
}

pub fn run_logs_profiles_rename(state_dir: &std::path::Path, from: &str, to: &str) -> Result<u8> {
    moosicbox_log_watch::profile_rename(&logs_watch_state_file_path(state_dir), from, to)
        .map_err(log_watch_error)?;
    switchy_process::println!("renamed profile '{from}' -> '{to}'");
    Ok(0)
}

pub fn run_logs_path(json: bool) -> Result<u8> {
    let path = active_log_file_path();
    if json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "path": path }))
                .context("failed to encode log path json")?
        );
    } else {
        switchy_process::println!("{}", path.display());
    }
    Ok(0)
}

pub fn active_log_file_path() -> PathBuf {
    active_log_file_path_at(&ConfigPaths::default())
}

fn active_log_file_path_at(paths: &ConfigPaths) -> PathBuf {
    let segmented = paths
        .logs_dir()
        .join("server")
        .join("latest")
        .join("latest.log");
    if switchy_fs::exists(&segmented) {
        return segmented;
    }
    bmux_diagnostic_log::newest_segment(&paths.logs_dir().join("bmux.log"))
}

fn active_log_watch_dir() -> PathBuf {
    let segmented_dir = ConfigPaths::default()
        .logs_dir()
        .join("server")
        .join("latest");
    if switchy_fs::exists(&segmented_dir) {
        segmented_dir
    } else {
        ConfigPaths::default().logs_dir()
    }
}

fn active_log_watch_prefix() -> &'static str {
    if switchy_fs::exists(
        ConfigPaths::default()
            .logs_dir()
            .join("server")
            .join("latest"),
    ) {
        "server"
    } else {
        BMUX_LOG_FILE_PREFIX
    }
}

fn logs_watch_state_file_path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("runtime").join("logs-watch-state.json")
}
