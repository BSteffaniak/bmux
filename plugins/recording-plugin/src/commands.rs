use crate::recording_runtime::maintenance::{self, recording_outcome};
use crate::recording_runtime::{RecordingOutcome, RecordingOutcomeState};
use crate::{RecordingOwner, auto_export_output_path, export, replay};
use bmux_error::{Context, Result};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError, PluginHostServices, rt};
use bmux_recording_plugin_api::{
    RecordingExportFormat, recording_commands, recording_failure_events_v1::RecordingFailure,
    recording_failures_v1, recording_state, recording_types,
};
use bmux_recording_protocol::{
    RecordingEventEnvelope as ProtocolRecordingEventEnvelope, RecordingEventKind,
    RecordingPayload as ProtocolRecordingPayload, RecordingRollingClearReport,
    RecordingRollingStatus, RecordingStatus, RecordingSummary, read_frames,
};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;
use switchy_process::IsTerminal;
use switchy_uuid::Uuid;

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;
type RecordingEventEnvelope = ProtocolRecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayMode {
    Watch,
    Interactive,
    Verify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListSort {
    Started,
    Name,
    Events,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListStatus {
    All,
    Active,
    Done,
}

#[derive(Debug, Default)]
struct ArgCursor<'a> {
    args: &'a [String],
}

impl<'a> ArgCursor<'a> {
    fn new(args: &'a [String]) -> Self {
        Self { args }
    }

    fn positional(&self) -> Vec<&'a str> {
        let mut result = Vec::new();
        let mut iter = self.args.iter().map(String::as_str).peekable();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                result.extend(iter);
                break;
            }
            if arg.starts_with("--") {
                if !arg.contains('=') && flag_takes_value(arg.trim_start_matches("--")) {
                    let _ = iter.next();
                }
                continue;
            }
            if arg == "-o" {
                let _ = iter.next();
                continue;
            }
            result.push(arg);
        }
        result
    }

    fn has_flag(&self, name: &str) -> bool {
        let long = format!("--{name}");
        self.args.iter().any(|arg| arg == &long)
    }

    fn option(&self, name: &str) -> Option<String> {
        let long = format!("--{name}");
        let prefix = format!("--{name}=");
        let mut iter = self.args.iter();
        while let Some(arg) = iter.next() {
            if let Some(value) = arg.strip_prefix(&prefix) {
                return Some(value.to_string());
            }
            if arg == &long {
                return iter.next().cloned();
            }
        }
        None
    }

    fn short_option(&self, name: &str) -> Option<String> {
        let short = format!("-{name}");
        let mut iter = self.args.iter();
        while let Some(arg) = iter.next() {
            if arg == &short {
                return iter.next().cloned();
            }
        }
        None
    }

    fn multi_options(&self, name: &str) -> Vec<String> {
        let long = format!("--{name}");
        let prefix = format!("--{name}=");
        let mut result = Vec::new();
        let mut iter = self.args.iter();
        while let Some(arg) = iter.next() {
            if let Some(value) = arg.strip_prefix(&prefix) {
                result.push(value.to_string());
            } else if arg == &long
                && let Some(value) = iter.next()
            {
                result.push(value.clone());
            }
        }
        result
    }

    fn u64_option(&self, name: &str) -> Result<Option<u64>> {
        self.option(name)
            .map(|value| {
                value
                    .parse::<u64>()
                    .with_context(|| format!("invalid --{name} value '{value}'"))
            })
            .transpose()
    }

    fn u32_option(&self, name: &str) -> Result<Option<u32>> {
        self.u64_option(name)?
            .map(|value| u32::try_from(value).context("value does not fit in u32"))
            .transpose()
    }

    fn usize_option(&self, name: &str) -> Result<Option<usize>> {
        self.u64_option(name)?
            .map(|value| usize::try_from(value).context("value does not fit in usize"))
            .transpose()
    }

    fn f64_option(&self, name: &str) -> Result<Option<f64>> {
        self.option(name)
            .map(|value| {
                value
                    .parse::<f64>()
                    .with_context(|| format!("invalid --{name} value '{value}'"))
            })
            .transpose()
    }
}

fn flag_takes_value(name: &str) -> bool {
    matches!(
        name.split_once('=').map_or(name, |(name, _)| name),
        "session-id"
            | "name"
            | "profile"
            | "kind"
            | "event-kind"
            | "rolling-window-secs"
            | "rolling-event-kind"
            | "last-seconds"
            | "start-epoch-ms"
            | "end-epoch-ms"
            | "export-fps"
            | "older-than"
            | "older-than-days"
            | "limit"
            | "sort"
            | "order"
            | "status"
            | "query"
            | "output"
            | "mode"
            | "speed"
            | "compare-recording"
            | "ignore"
            | "pane"
            | "size"
            | "idle-limit"
            | "view-client"
            | "format"
            | "fps"
    )
}

pub(crate) async fn run_recording_command(
    owner: &RecordingOwner,
    cx: &Call,
    context: &NativeCommandContext,
) -> std::result::Result<i32, PluginCommandError> {
    let host = cx.require_host(&context.command)?;
    run_recording_command_inner(owner, host, context)
        .await
        .map_err(|error| {
            let code = if verifies(context) {
                EXIT_VERIFY_UNDECIDED
            } else {
                bmux_plugin_sdk::EXIT_ERROR
            };
            PluginCommandError::new(code, error.to_string())
        })
}

/// Verifying exits as `diff` does: 0 for the same, 1 for a difference, and this
/// when it could not tell.
const EXIT_VERIFY_UNDECIDED: i32 = 2;

fn verifies(context: &NativeCommandContext) -> bool {
    let mode = || ArgCursor::new(&context.arguments).option("mode");
    context.command == "recording-verify-smoke"
        || (context.command == "recording-replay" && mode().as_deref() == Some("verify"))
}

async fn run_recording_command_inner(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
) -> Result<i32> {
    let args = ArgCursor::new(&context.arguments);
    match context.command.as_str() {
        "recording-start" => run_start(host, &args).await,
        "recording-stop" => run_stop(owner, host, context, &args).await,
        "recording-status" => run_status(owner, host, context, &args).await,
        "recording-path" => run_path(owner, context, &args),
        "recording-list" => run_list(owner, host, context, &args).await,
        "recording-delete" => run_delete(owner, host, context, &args).await,
        "recording-delete-all" => run_delete_all(owner, host, context, &args).await,
        "recording-cut" => run_cut(host, &args).await,
        "recording-inspect" => run_inspect(owner, host, context, &args).await,
        "recording-analyze" => run_analyze(owner, host, context, &args).await,
        "recording-replay" => run_replay(owner, host, context, &args).await,
        "recording-verify-smoke" => run_verify_smoke(owner, host, context, &args).await,
        "recording-prune" => run_prune(owner, host, context, &args).await,
        "server-recording" => run_server_recording(host, context).await,
        "playbook-from-recording" => run_playbook_from_recording(owner, host, context, &args).await,
        _ => Err(bmux_error::err!(
            "unknown recording command '{}'",
            context.command
        )),
    }
}

fn commands_client(host: &PluginHostServices) -> recording_commands::v3::Client {
    recording_commands::v3::Client::remote(host.clone())
}

fn state_client(host: &PluginHostServices) -> recording_state::v1::Client {
    recording_state::v1::Client::remote(host.clone())
}

/// The failed recording (the rolling one, or the manual one) the server still holds. `None` when
/// there is none, or no server that can say.
async fn current_failure(host: &PluginHostServices, rolling: bool) -> Option<RecordingFailure> {
    current_failures(host)
        .await
        .into_iter()
        .find(|failure| failure.rolling == rolling)
}

async fn current_failures(host: &PluginHostServices) -> Vec<RecordingFailure> {
    recording_failures_v1::v1::Client::remote(host.clone())
        .list()
        .await
        .unwrap_or_default()
}

/// How `recording` ended, when its writer did not finish it. The server knows of a failure that
/// the disk had no room to note.
fn outcome_of(
    recording: &RecordingSummary,
    failures: &[RecordingFailure],
) -> Option<RecordingOutcome> {
    recording_outcome(Path::new(&recording.path)).or_else(|| {
        failures
            .iter()
            .find(|failure| failure.recording_id == recording.id)
            .map(|failure| RecordingOutcome::failed(&failure.reason))
    })
}

fn print_failure(failure: &RecordingFailure) {
    switchy_process::println!(
        "failed recording: {} reason={} path={}",
        failure.recording_id,
        failure.reason,
        failure.path
    );
}

fn dispatch_failed(error: &author::Error) -> bmux_error::Error {
    bmux_error::err!("{}", error.message)
}

async fn run_start(host: &PluginHostServices, args: &ArgCursor<'_>) -> Result<i32> {
    let session_id = args
        .option("session-id")
        .map(|value| Uuid::parse_str(&value).context("invalid --session-id UUID"))
        .transpose()?;
    let capture_input = !args.has_flag("no-capture-input");
    let name = normalize_recording_name(args.option("name").as_deref())?;
    let profile_arg = args.option("profile");
    let profile = profile_arg.as_deref().map(parse_profile).transpose()?;
    let event_kinds_raw = args.multi_options("kind");
    let event_kinds_raw = if event_kinds_raw.is_empty() {
        args.multi_options("event-kind")
    } else {
        event_kinds_raw
    };
    let event_kinds = if event_kinds_raw.is_empty() {
        profile.map(|profile| default_event_kinds_for_profile(profile, capture_input))
    } else {
        Some(
            event_kinds_raw
                .iter()
                .map(|value| parse_event_kind(value).map(Into::into))
                .collect::<Result<Vec<_>>>()?,
        )
    };
    let response = commands_client(host)
        .start(session_id, capture_input, name, profile, event_kinds)
        .await
        .map_err(|error| dispatch_failed(&error))?;
    let summary: RecordingSummary = response.map_err(recording_plugin_error)?.into();
    switchy_process::println!(
        "recording started: {} name={} (capture_input={} profile={:?} kinds={})",
        summary.id,
        summary.name.as_deref().unwrap_or("-"),
        summary.capture_input,
        summary.profile,
        summary
            .event_kinds
            .iter()
            .map(|kind| recording_event_kind_name(*kind))
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(0)
}

async fn run_stop(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let recording_id = args
        .positional()
        .first()
        .map(|value| Uuid::parse_str(value).context("invalid recording id"))
        .transpose()?;
    let response = commands_client(host)
        .stop(recording_id)
        .await
        .map_err(|error| dispatch_failed(&error))?;
    let stopped_id = response.map_err(recording_plugin_error)?;
    switchy_process::println!("recording stopped: {stopped_id}");
    let owner = owner.clone();
    let context = context.clone();
    author::blocking("recording-stop-export", move || {
        maybe_auto_export_stopped_recording(&owner, &context, stopped_id);
    })
    .await?;
    Ok(0)
}

fn maybe_auto_export_stopped_recording(
    owner: &RecordingOwner,
    context: &NativeCommandContext,
    recording_id: Uuid,
) {
    let settings = owner.current_auto_export_settings(None);
    if !settings.enabled {
        return;
    }
    let Ok(root) = owner.recordings_root_for_command(context) else {
        return;
    };
    let recording_dir = root.join(recording_id.to_string());
    let output_path = auto_export_output_path(
        &recording_dir,
        settings.output_dir.as_deref(),
        recording_id,
        settings.export.format,
    );
    let output = output_path.display().to_string();
    owner.publish_recording_export_started(recording_id, output.clone());
    match export::export_recording_from_root(
        &root,
        &recording_id.to_string(),
        &output,
        settings.fps,
        settings.scale_percent,
        &settings.export,
    ) {
        Ok(written) => {
            let output = written.display().to_string();
            switchy_process::println!("recording exported: {output}");
            owner.publish_recording_export_completed(recording_id, output);
        }
        Err(error) => {
            let reason = error.to_string();
            owner.publish_recording_export_failed(recording_id, output.clone(), reason.clone());
            switchy_process::eprintln!("bmux warning: recording auto-export failed: {reason}");
        }
    }
}

async fn run_status(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let json = args.has_flag("json");
    let runtime_status: RecordingStatus = match state_client(host).status().await {
        Ok(status) => status.into(),
        Err(_) => RecordingStatus {
            active: None,
            queue_len: 0,
        },
    };
    let failure = current_failure(host, false).await;
    let root = owner.recordings_root_for_command(context)?;
    let usage = collect_recording_storage_usage(&root)?;
    if json {
        let payload = serde_json::json!({
            "active": runtime_status.active,
            "failed": failure,
            "queue_len": runtime_status.queue_len,
            "root_path": root,
            "usage": usage,
        });
        switchy_process::println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }
    switchy_process::println!("recordings root: {}", root.display());
    if let Some(active) = runtime_status.active {
        switchy_process::println!(
            "active recording: {} name={} events={} bytes={} capture_input={} profile={:?} kinds={} path={}",
            active.id,
            active.name.as_deref().unwrap_or("-"),
            active.event_count,
            active.payload_bytes,
            active.capture_input,
            active.profile,
            active
                .event_kinds
                .iter()
                .map(|kind| recording_event_kind_name(*kind))
                .collect::<Vec<_>>()
                .join(","),
            active.path
        );
    } else {
        switchy_process::println!("active recording: none");
    }
    if let Some(failure) = &failure {
        print_failure(failure);
    }
    switchy_process::println!("queue length: {}", runtime_status.queue_len);
    switchy_process::println!(
        "usage: bytes={} ({}) files={} dirs={} recordings={}",
        usage.bytes,
        format_byte_size(usage.bytes),
        usage.files,
        usage.directories,
        usage.recording_dirs
    );
    Ok(0)
}

fn run_path(
    owner: &RecordingOwner,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let root = owner.recordings_root_for_command(context)?;
    if args.has_flag("json") {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "path": root }))?
        );
    } else {
        switchy_process::println!("{}", root.display());
    }
    Ok(0)
}

async fn run_playbook_from_recording(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let positional = args.positional();
    let Some(recording_id) = positional.first() else {
        bmux_error::bail!("playbook from-recording requires a recording id/name or unique prefix");
    };
    let recording = load_recording(owner, host, context, recording_id).await?;
    let conversion = crate::from_recording::events_to_playbook(&recording.events, recording.damage);
    for warning in &conversion.warnings {
        eprintln!("warning: {warning}");
    }
    let playbook_dsl = conversion.playbook;
    if let Some(output) = args.option("output").or_else(|| args.short_option("o")) {
        // It holds what was typed, as the recording does, which is private too.
        crate::platform::create_private(Path::new(&output))
            .and_then(|mut file| std::io::Write::write_all(&mut file, playbook_dsl.as_bytes()))
            .with_context(|| format!("failed writing playbook to {output}"))?;
        switchy_process::println!("wrote playbook to {output}");
    } else {
        switchy_process::print!("{playbook_dsl}");
    }
    Ok(0)
}

async fn run_server_recording(
    host: &PluginHostServices,
    context: &NativeCommandContext,
) -> Result<i32> {
    let Some(subcommand) = context.arguments.first().map(String::as_str) else {
        bmux_error::bail!(
            "server recording requires a subcommand: start, stop, status, path, clear"
        );
    };
    let args = ArgCursor::new(&context.arguments[1..]);
    match subcommand {
        "start" => run_server_recording_start(host, &args).await,
        "stop" => run_server_recording_stop(host).await,
        "status" => run_server_recording_status(host, &args).await,
        "path" => run_server_recording_path(host, &args).await,
        "clear" => run_server_recording_clear(host, &args).await,
        other => bmux_error::bail!("unknown server recording subcommand '{other}'"),
    }
}

async fn run_server_recording_start(
    host: &PluginHostServices,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let event_kinds_raw = args.multi_options("rolling-event-kind");
    let event_kinds = if args.has_flag("rolling-event-kind-all") {
        Some(
            all_recording_event_kinds()
                .into_iter()
                .map(Into::into)
                .collect(),
        )
    } else if event_kinds_raw.is_empty() {
        None
    } else {
        Some(
            event_kinds_raw
                .iter()
                .map(|value| parse_event_kind(value).map(Into::into))
                .collect::<Result<Vec<_>>>()?,
        )
    };
    let options = recording_types::RecordingRollingStartOptions {
        window_secs: args.u64_option("rolling-window-secs")?,
        name: normalize_recording_name(args.option("name").as_deref())?,
        event_kinds,
        capture_input: bool_flag_override(
            args.has_flag("rolling-capture-input"),
            args.has_flag("no-rolling-capture-input"),
            "rolling-capture-input",
        )?,
        capture_output: bool_flag_override(
            args.has_flag("rolling-capture-output"),
            args.has_flag("no-rolling-capture-output"),
            "rolling-capture-output",
        )?,
        capture_events: bool_flag_override(
            args.has_flag("rolling-capture-events"),
            args.has_flag("no-rolling-capture-events"),
            "rolling-capture-events",
        )?,
        capture_protocol_replies: bool_flag_override(
            args.has_flag("rolling-capture-protocol-replies"),
            args.has_flag("no-rolling-capture-protocol-replies"),
            "rolling-capture-protocol-replies",
        )?,
        capture_images: bool_flag_override(
            args.has_flag("rolling-capture-images"),
            args.has_flag("no-rolling-capture-images"),
            "rolling-capture-images",
        )?,
    };
    let response: std::result::Result<
        recording_types::RecordingSummary,
        recording_types::RecordingError,
    > = commands_client(host)
        .rolling_start(options)
        .await
        .map_err(|error| dispatch_failed(&error))?;
    let recording: RecordingSummary = response.map_err(recording_plugin_error)?.into();
    switchy_process::println!(
        "server rolling recording started: {} name={} path={}",
        recording.id,
        recording.name.as_deref().unwrap_or("-"),
        recording.path
    );
    Ok(0)
}

async fn run_server_recording_stop(host: &PluginHostServices) -> Result<i32> {
    let response: std::result::Result<Uuid, recording_types::RecordingError> =
        commands_client(host)
            .rolling_stop()
            .await
            .map_err(|error| dispatch_failed(&error))?;
    let recording_id = response.map_err(recording_plugin_error)?;
    switchy_process::println!("server rolling recording stopped: {recording_id}");
    Ok(0)
}

async fn fetch_server_recording_status(
    host: &PluginHostServices,
) -> Result<RecordingRollingStatus> {
    let status: recording_types::RecordingRollingStatus = state_client(host)
        .rolling_status()
        .await
        .map_err(|error| dispatch_failed(&error))?;
    Ok(status.into())
}

async fn run_server_recording_status(
    host: &PluginHostServices,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let status = fetch_server_recording_status(host).await?;
    let failure = current_failure(host, true).await;
    if args.has_flag("json") {
        let mut payload = serde_json::to_value(&status)?;
        if let Some(fields) = payload.as_object_mut() {
            fields.insert("failed".to_string(), serde_json::to_value(&failure)?);
        }
        switchy_process::println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    switchy_process::println!("rolling root: {}", status.root_path);
    switchy_process::println!(
        "auto-start: {}",
        if status.auto_start {
            "enabled"
        } else {
            "disabled"
        }
    );
    switchy_process::println!(
        "configured: {}",
        if status.available { "yes" } else { "no" }
    );
    match status.rolling_window_secs {
        Some(window_secs) => switchy_process::println!("window seconds: {window_secs}"),
        None => switchy_process::println!("window seconds: unset"),
    }
    if status.event_kinds.is_empty() {
        switchy_process::println!("event kinds: none");
    } else {
        switchy_process::println!(
            "event kinds: {}",
            status
                .event_kinds
                .iter()
                .map(|kind| recording_event_kind_name(*kind))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(active) = status.active {
        switchy_process::println!(
            "active: {} name={} events={} bytes={} ({}) path={}",
            active.id,
            active.name.as_deref().unwrap_or("-"),
            active.event_count,
            active.payload_bytes,
            format_byte_size(active.payload_bytes),
            active.path
        );
    } else {
        switchy_process::println!("active: none");
    }
    if let Some(failure) = &failure {
        print_failure(failure);
    }
    switchy_process::println!(
        "usage: bytes={} ({}) files={} dirs={} recordings={}",
        status.usage.bytes,
        format_byte_size(status.usage.bytes),
        status.usage.files,
        status.usage.directories,
        status.usage.recording_dirs
    );
    Ok(0)
}

async fn run_server_recording_path(host: &PluginHostServices, args: &ArgCursor<'_>) -> Result<i32> {
    let status = fetch_server_recording_status(host).await?;
    if args.has_flag("json") {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "path": status.root_path }))?
        );
    } else {
        switchy_process::println!("{}", status.root_path);
    }
    Ok(0)
}

async fn run_server_recording_clear(
    host: &PluginHostServices,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let restart_if_active = !args.has_flag("no-restart");
    let report: RecordingRollingClearReport = commands_client(host)
        .rolling_clear(restart_if_active)
        .await
        .map_err(|error| dispatch_failed(&error))?
        .into();

    if args.has_flag("json") {
        switchy_process::println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    switchy_process::println!("rolling root: {}", report.root_path);
    switchy_process::println!(
        "usage before: bytes={} ({}) files={} dirs={} recordings={}",
        report.usage_before.bytes,
        format_byte_size(report.usage_before.bytes),
        report.usage_before.files,
        report.usage_before.directories,
        report.usage_before.recording_dirs
    );
    switchy_process::println!(
        "usage after: bytes={} ({}) files={} dirs={} recordings={}",
        report.usage_after.bytes,
        format_byte_size(report.usage_after.bytes),
        report.usage_after.files,
        report.usage_after.directories,
        report.usage_after.recording_dirs
    );
    if report.was_active {
        switchy_process::println!("was active: yes");
        if let Some(recording_id) = report.stopped_recording_id {
            switchy_process::println!("stopped recording: {recording_id}");
        }
    } else {
        switchy_process::println!("was active: no");
    }
    if report.restarted {
        if let Some(recording) = report.restarted_recording {
            switchy_process::println!(
                "restarted: yes id={} name={} path={}",
                recording.id,
                recording.name.as_deref().unwrap_or("-"),
                recording.path
            );
        } else {
            switchy_process::println!("restarted: yes");
        }
    } else {
        switchy_process::println!("restarted: no");
    }
    Ok(0)
}

fn bool_flag_override(enabled: bool, disabled: bool, name: &str) -> Result<Option<bool>> {
    if enabled && disabled {
        bmux_error::bail!("--{name} conflicts with --no-{name}");
    }
    Ok(if enabled {
        Some(true)
    } else if disabled {
        Some(false)
    } else {
        None
    })
}

async fn run_list(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let json = args.has_flag("json");
    let sort = args
        .option("sort")
        .as_deref()
        .map(parse_list_sort)
        .transpose()?
        .unwrap_or(ListSort::Started);
    let order = args
        .option("order")
        .as_deref()
        .map(parse_list_order)
        .transpose()?
        .unwrap_or(default_list_order(sort));
    let status = args
        .option("status")
        .as_deref()
        .map(parse_list_status)
        .transpose()?
        .unwrap_or(ListStatus::All);
    let limit = args.usize_option("limit")?;
    let all = args.has_flag("all");
    let query = args.option("query");
    let mut recordings = list_or_query_recordings(owner, host, context).await?;
    recordings = filter_recordings(recordings, status, query.as_deref());
    sort_recordings(&mut recordings, sort, order);
    let total_count = recordings.len();
    if !all {
        recordings.truncate(limit.unwrap_or(if json { usize::MAX } else { 50 }));
    }
    let failures = current_failures(host).await;
    if json {
        let listed = recordings
            .iter()
            .map(|recording| {
                let mut listed = serde_json::to_value(recording)?;
                if let (Some(outcome), Some(fields)) =
                    (outcome_of(recording, &failures), listed.as_object_mut())
                {
                    fields.insert("outcome".to_string(), serde_json::to_value(outcome)?);
                }
                Ok(listed)
            })
            .collect::<Result<Vec<_>>>()?;
        switchy_process::println!("{}", serde_json::to_string_pretty(&listed)?);
        return Ok(0);
    }
    if recordings.is_empty() {
        switchy_process::println!("no recordings");
        return Ok(0);
    }
    switchy_process::println!(
        "{:<36} {:<18} {:<11} {:>8} {:>10}",
        "ID",
        "NAME",
        "STATUS",
        "EVENTS",
        "SIZE"
    );
    for recording in &recordings {
        switchy_process::println!(
            "{:<36} {:<18} {:<11} {:>8} {:>10}",
            recording.id,
            truncate_for_table(recording.name.as_deref().unwrap_or("-"), 18),
            recording_status_label(recording, &failures),
            recording.event_count,
            format_byte_size(recording.payload_bytes)
        );
    }
    if total_count > recordings.len() {
        switchy_process::println!(
            "showing {} of {} recordings (use --limit N or --all)",
            recordings.len(),
            total_count
        );
    }
    Ok(0)
}

async fn run_delete(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let Some(raw) = args.positional().first().copied() else {
        bmux_error::bail!("recording delete requires a recording id/name");
    };
    let recordings = list_or_query_recordings(owner, host, context).await?;
    let resolved = resolve_recording_id_prefix(raw, &recordings)?;
    if let Ok(response) = commands_client(host).delete(resolved).await {
        let deleted = response.map_err(recording_plugin_error)?;
        switchy_process::println!("deleted recording {deleted}");
    } else {
        let (_, dir) = maintenance::set_aside_recording(
            &owner.recordings_root_for_command(context)?,
            resolved,
        )?;
        maintenance::remove_set_aside(&dir, &maintenance::remove_tree)?;
        switchy_process::println!("deleted recording {resolved}");
    }
    Ok(0)
}

async fn run_delete_all(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    if !args.has_flag("yes")
        && !author::blocking(
            "recording-confirm-delete-all",
            confirm_delete_all_recordings,
        )
        .await??
    {
        switchy_process::println!("skipped recording delete-all");
        return Ok(0);
    }
    let deleted_count = match commands_client(host).delete_all().await {
        Ok(count) => usize::try_from(count).unwrap_or(usize::MAX),
        Err(_) => maintenance::delete_all_recordings(
            &owner.recordings_root_for_command(context)?,
            &maintenance::remove_tree,
        )?,
    };
    switchy_process::println!("deleted {deleted_count} recordings");
    Ok(0)
}

async fn run_cut(host: &PluginHostServices, args: &ArgCursor<'_>) -> Result<i32> {
    let window = CutArgs {
        last_seconds: args.u64_option("last-seconds")?,
        start_epoch_ms: args.u64_option("start-epoch-ms")?,
        end_epoch_ms: args.u64_option("end-epoch-ms")?,
    };
    window.validate()?;
    let export_fps = args.u32_option("export-fps")?;
    let name = normalize_recording_name(args.option("name").as_deref())?;
    let without_input = args.has_flag("without-input");
    let job = queue_cut_generated_and_wait(host, window, name, export_fps, without_input).await?;
    let recording_path = job.recording_path.as_deref().unwrap_or("-");
    let export_path = job.export_output_path.as_deref();
    match job.status {
        recording_types::RecordingJobStatus::Completed => {
            if let Some(output) = export_path {
                switchy_process::println!("recording exported: {output}");
            }
            switchy_process::println!("recording cut created: {recording_path}");
            Ok(0)
        }
        recording_types::RecordingJobStatus::Failed if job.recording_id.is_some() => {
            let reason = job.error.as_deref().unwrap_or("recording export failed");
            switchy_process::eprintln!(
                "bmux warning: recording cut created but export failed: {reason}"
            );
            switchy_process::println!("recording cut created: {recording_path}");
            Ok(0)
        }
        recording_types::RecordingJobStatus::Failed => {
            let reason = job
                .error
                .unwrap_or_else(|| "recording cut failed".to_string());
            Err(bmux_error::Error::msg(reason))
        }
        _ if job.recording_id.is_some() => {
            switchy_process::println!("recording cut created: {recording_path}");
            if let Some(output) = export_path {
                switchy_process::println!("recording export continues in the background: {output}");
            } else {
                switchy_process::println!("recording export continues in the background");
            }
            Ok(0)
        }
        other => Err(bmux_error::err!(
            "recording cut job ended unexpectedly with status {other:?}"
        )),
    }
}

/// `recording cut` window flags: `--last-seconds`, or `--start-epoch-ms` with an optional
/// `--end-epoch-ms` (wall-clock milliseconds since the Unix epoch).
#[derive(Debug, Clone, Copy)]
struct CutArgs {
    last_seconds: Option<u64>,
    start_epoch_ms: Option<u64>,
    end_epoch_ms: Option<u64>,
}

impl CutArgs {
    fn validate(self) -> Result<()> {
        if self.last_seconds.is_some() && self.start_epoch_ms.is_some() {
            bmux_error::bail!("--last-seconds conflicts with --start-epoch-ms")
        }
        if self.end_epoch_ms.is_some() && self.start_epoch_ms.is_none() {
            bmux_error::bail!("--end-epoch-ms requires --start-epoch-ms")
        }
        Ok(())
    }
}

async fn queue_cut_generated_and_wait(
    host: &PluginHostServices,
    window: CutArgs,
    name: Option<String>,
    export_fps: Option<u32>,
    without_input: bool,
) -> Result<recording_types::RecordingJob> {
    let job = commands_client(host)
        .queue_cut(
            window.last_seconds,
            name,
            export_fps,
            window.start_epoch_ms,
            window.end_epoch_ms,
            Some(without_input),
        )
        .await
        .map_err(|error| {
            bmux_error::err!("recording queue-cut dispatch failed: {}", error.message)
        })?;
    switchy_process::println!("recording cut queued: {}", job.id);
    let state = state_client(host);
    wait_for_cut_job(job, CUT_POLL_INTERVAL, CUT_WAIT_TIMEOUT, |job_id| {
        let state = &state;
        async move {
            state.job_status(job_id).await.map_err(|error| {
                bmux_error::err!("recording job-status dispatch failed: {}", error.message)
            })
        }
    })
    .await
}

/// Interval between `recording cut` job-status polls.
const CUT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Upper bound on how long `recording cut` waits for the recording to be created.
///
/// Only the cut itself is awaited; an auto-export keeps running on the server after
/// the command returns.
const CUT_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Whether the CLI has what it needs from a cut job.
///
/// The cut is done once the job carries its recording or reaches a terminal status.
/// GIF auto-export runs afterwards on the server and can take far longer than the
/// cut, so the command reports the recording instead of blocking on the export.
const fn cut_job_settled(job: &recording_types::RecordingJob) -> bool {
    job.recording_id.is_some()
        || matches!(
            job.status,
            recording_types::RecordingJobStatus::Completed
                | recording_types::RecordingJobStatus::Failed
        )
}

/// Poll `fetch` until the cut job settles, failing explicitly if the job disappears
/// or `timeout` elapses first.
async fn wait_for_cut_job<F>(
    mut job: recording_types::RecordingJob,
    poll_interval: Duration,
    timeout: Duration,
    mut fetch: impl FnMut(Uuid) -> F,
) -> Result<recording_types::RecordingJob>
where
    F: std::future::Future<Output = Result<Option<recording_types::RecordingJob>>>,
{
    let started = std::time::Instant::now();
    while !cut_job_settled(&job) {
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            bmux_error::bail!(
                "timed out after {}s waiting for recording cut job {} (last status {:?}); \
                 it may still finish on the server, see `bmux recording list`",
                timeout.as_secs(),
                job.id,
                job.status
            );
        }
        rt::time::sleep(poll_interval.min(timeout.saturating_sub(elapsed))).await;
        let job_id = job.id;
        job = fetch(job_id)
            .await?
            .ok_or_else(|| bmux_error::err!("recording job disappeared: {job_id}"))?;
    }
    Ok(job)
}

async fn run_prune(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let older_than = args
        .u64_option("older-than")?
        .or(args.u64_option("older-than-days")?);
    let json = args.has_flag("json");
    let deleted_count = match commands_client(host).prune(older_than).await {
        Ok(count) => usize::try_from(count).unwrap_or(usize::MAX),
        Err(_) => crate::prune_old_recordings(
            &owner.recordings_root_for_command(context)?,
            older_than.unwrap_or(30),
        )?,
    };
    if json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "deleted_count": deleted_count,
                "older_than_days": older_than,
            }))?
        );
    } else if deleted_count > 0 {
        switchy_process::println!("pruned {deleted_count} recording(s)");
    } else {
        switchy_process::println!("no recordings to prune");
    }
    Ok(0)
}

async fn run_inspect(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let Some(recording_id) = args.positional().first().copied() else {
        bmux_error::bail!("recording inspect requires a recording id/name");
    };
    let limit = args.usize_option("limit")?.unwrap_or(20).max(1);
    let kind = args.option("kind").map(|value| value.to_ascii_lowercase());
    let json = args.has_flag("json");
    let events = load_recording_events(owner, host, context, recording_id).await?;
    let filtered = events
        .into_iter()
        .filter(|event| {
            kind.as_ref()
                .is_none_or(|kind| recording_event_kind_name(event.kind) == *kind)
        })
        .take(limit)
        .collect::<Vec<_>>();
    if json {
        switchy_process::println!("{}", serde_json::to_string_pretty(&filtered)?);
        return Ok(0);
    }
    for event in filtered {
        switchy_process::println!(
            "seq={} t={} kind={:?} session={:?} pane={:?} client={:?}",
            event.seq,
            event.mono_ns,
            event.kind,
            event.session_id,
            event.pane_id,
            event.client_id
        );
    }
    Ok(0)
}

async fn run_analyze(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let Some(recording_id) = args.positional().first().copied() else {
        bmux_error::bail!("recording analyze requires a recording id/name");
    };
    if !args.has_flag("perf") {
        bmux_error::bail!("recording analyze currently supports only --perf");
    }
    let json = args.has_flag("json");
    let summary = resolve_recording_summary(owner, host, context, recording_id).await?;
    let events = load_recording_events(owner, host, context, recording_id).await?;
    let report = analyze_perf_events(&events, event_kinds_include_custom(&summary.event_kinds));
    if json {
        switchy_process::println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_perf_analysis_text(&report);
    }
    Ok(0)
}

async fn run_replay(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let Some(recording_id) = args.positional().first().copied() else {
        bmux_error::bail!("recording replay requires a recording id/name");
    };
    let mode = args
        .option("mode")
        .as_deref()
        .map(parse_replay_mode)
        .transpose()?
        .unwrap_or(ReplayMode::Watch);
    if mode == ReplayMode::Verify {
        let report = verify_recording_report(
            owner,
            host,
            context,
            recording_id,
            args.option("compare-recording").as_deref(),
            args.option("ignore").as_deref(),
        )
        .await?;
        for warning in &report.warnings {
            switchy_process::eprintln!("warning: {warning}");
        }
        switchy_process::println!("verify {}: {}", report.result.word(), report.reason);
        return Ok(report.result.exit_code());
    }
    let speed = replay::parse_speed(args.f64_option("speed")?)?;
    let idle_limit = replay::IdleLimit::parse(args.option("idle-limit").as_deref())?;
    let timeline = load_timeline(owner, host, context, args, recording_id).await?;
    let player = replay::Player::new(timeline, speed, idle_limit)?;
    replay::play(player, mode == ReplayMode::Interactive).await?;
    Ok(0)
}

/// What a replay shows: a client's display, or one pane when `--pane` or
/// `--size` ask for it or there is no display track.
async fn load_timeline(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
    recording_id: &str,
) -> Result<replay::Timeline> {
    let choice = replay::PaneChoice::parse(args.option("pane"), args.option("size").as_deref())?;
    let view_client = args
        .option("view-client")
        .map(|id| Uuid::parse_str(&id).with_context(|| format!("invalid --view-client '{id}'")))
        .transpose()?;
    if choice.is_explicit() && view_client.is_some() {
        bmux_error::bail!("--view-client shows a display; it excludes --pane and --size");
    }
    let recording = resolve_supported_recording(owner, host, context, recording_id).await?;
    if !choice.is_explicit() {
        let directory = owner
            .recordings_root_for_command(context)?
            .join(recording.id.to_string());
        if let Some(timeline) = export::display_timeline(&directory, view_client)? {
            return Ok(timeline);
        }
        if view_client.is_some() {
            bmux_error::bail!("the display track of that client is empty");
        }
    }
    let events = load_recording_events(owner, host, context, recording_id).await?;
    replay::Timeline::from_pane(&events, &choice)
}

/// Whether a `recording export` writes an asciicast: `--format` says so, or
/// without one the output file's name does.
pub(crate) fn exports_asciicast(context: &NativeCommandContext) -> bool {
    let args = ArgCursor::new(&context.arguments);
    match args.option("format").as_deref() {
        None | Some("auto") => args
            .option("output")
            .and_then(|output| export::named_format(&output))
            .is_some_and(|format| format == RecordingExportFormat::Asciicast),
        Some(format) => format == "asciicast",
    }
}

pub(crate) async fn run_export_asciicast(
    owner: &RecordingOwner,
    cx: &Call,
    context: &NativeCommandContext,
) -> std::result::Result<i32, PluginCommandError> {
    let host = cx.require_host(&context.command)?;
    let output = export_asciicast(owner, host, context, &ArgCursor::new(&context.arguments))
        .await
        .map_err(|error| {
            PluginCommandError::failed(format!("recording export failed: {error:#}"))
        })?;
    cx.set_status_message(format!("recording export complete: {output}"));
    Ok(0)
}

async fn export_asciicast(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<String> {
    let Some(recording_id) = args.positional().first().copied() else {
        bmux_error::bail!("recording export requires a recording id/name");
    };
    let output = args
        .option("output")
        .context("recording export requires --output <PATH>")?;
    let summary = resolve_recording_summary(owner, host, context, recording_id).await?;
    let timeline = load_timeline(owner, host, context, args, recording_id).await?;
    let header = export::asciicast::Header {
        title: summary.name,
        started_epoch_ms: Some(summary.started_epoch_ms),
    };
    let path = output.clone();
    author::blocking("recording-export", move || {
        export::asciicast::export(&timeline, &header, Path::new(&path))
    })
    .await??;
    Ok(output)
}

async fn run_verify_smoke(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    args: &ArgCursor<'_>,
) -> Result<i32> {
    let Some(recording_id) = args.positional().first().copied() else {
        bmux_error::bail!("recording verify-smoke requires a recording id/name");
    };
    let report = verify_recording_report(
        owner,
        host,
        context,
        recording_id,
        args.option("compare-recording").as_deref(),
        args.option("ignore").as_deref(),
    )
    .await?;
    switchy_process::println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(report.result.exit_code())
}

fn recording_plugin_error(error: recording_types::RecordingError) -> bmux_error::Error {
    match error {
        recording_types::RecordingError::NoActive => bmux_error::err!("no active recording"),
        recording_types::RecordingError::Unavailable => {
            bmux_error::err!("recording runtime unavailable")
        }
        recording_types::RecordingError::Failed { reason } => bmux_error::Error::msg(reason),
    }
}

fn parse_profile(value: &str) -> Result<recording_types::RecordingProfile> {
    match value {
        "full" => Ok(recording_types::RecordingProfile::Full),
        "functional" => Ok(recording_types::RecordingProfile::Functional),
        "visual" => Ok(recording_types::RecordingProfile::Visual),
        _ => bmux_error::bail!("unsupported recording profile '{value}'"),
    }
}

fn parse_event_kind(value: &str) -> Result<RecordingEventKind> {
    match value.replace('-', "_").as_str() {
        "pane_input_raw" => Ok(RecordingEventKind::PaneInputRaw),
        "pane_output_raw" => Ok(RecordingEventKind::PaneOutputRaw),
        "protocol_reply_raw" => Ok(RecordingEventKind::ProtocolReplyRaw),
        "pane_image" => Ok(RecordingEventKind::PaneImage),
        "server_event" => Ok(RecordingEventKind::ServerEvent),
        "request_start" | "request_done" | "request_error" => {
            bmux_error::bail!("{}", crate::REQUEST_KINDS_REFUSED)
        }
        "custom" => Ok(RecordingEventKind::Custom),
        _ => bmux_error::bail!("unsupported recording event kind '{value}'"),
    }
}

fn all_recording_event_kinds() -> Vec<RecordingEventKind> {
    RecordingEventKind::RECORDED.to_vec()
}

pub(crate) fn default_event_kinds_for_profile(
    profile: recording_types::RecordingProfile,
    capture_input: bool,
) -> Vec<recording_types::RecordingEventKind> {
    let mut kinds = match profile {
        recording_types::RecordingProfile::Full => vec![
            RecordingEventKind::PaneOutputRaw,
            RecordingEventKind::ProtocolReplyRaw,
            RecordingEventKind::PaneImage,
            RecordingEventKind::ServerEvent,
            RecordingEventKind::Custom,
        ],
        recording_types::RecordingProfile::Functional => vec![
            RecordingEventKind::PaneOutputRaw,
            RecordingEventKind::PaneImage,
            RecordingEventKind::ServerEvent,
            RecordingEventKind::Custom,
        ],
        recording_types::RecordingProfile::Visual => vec![RecordingEventKind::PaneOutputRaw],
    };
    if capture_input && profile != recording_types::RecordingProfile::Visual {
        kinds.push(RecordingEventKind::PaneInputRaw);
    }
    kinds.into_iter().map(Into::into).collect()
}

fn normalize_recording_name(name: Option<&str>) -> Result<Option<String>> {
    name.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if value.len() > 128 {
                bmux_error::bail!("recording name must be at most 128 bytes");
            }
            Ok(value.to_string())
        })
        .transpose()
}

#[derive(Debug, serde::Serialize)]
struct RecordingStorageUsage {
    bytes: u64,
    files: u64,
    directories: u64,
    recording_dirs: u64,
}

fn collect_recording_storage_usage(root: &Path) -> Result<RecordingStorageUsage> {
    let mut usage = RecordingStorageUsage {
        bytes: 0,
        files: 0,
        directories: 0,
        recording_dirs: 0,
    };
    if !root.exists() {
        return Ok(usage);
    }
    collect_recording_storage_usage_recursive(root, true, &mut usage)?;
    Ok(usage)
}

fn collect_recording_storage_usage_recursive(
    path: &Path,
    is_root: bool,
    usage: &mut RecordingStorageUsage,
) -> Result<()> {
    for entry in
        std::fs::read_dir(path).with_context(|| format!("failed reading {}", path.display()))?
    {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if is_root && entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            usage.directories = usage.directories.saturating_add(1);
            if entry.path().join("manifest.json").exists() {
                usage.recording_dirs = usage.recording_dirs.saturating_add(1);
            }
            collect_recording_storage_usage_recursive(&entry.path(), false, usage)?;
        } else if file_type.is_file() {
            usage.files = usage.files.saturating_add(1);
            usage.bytes = usage
                .bytes
                .saturating_add(entry.metadata().map_or(0, |m| m.len()));
        }
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)] // Human-readable byte formatting tolerates rounded f64 units.
fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn recording_status_label(
    recording: &RecordingSummary,
    failures: &[RecordingFailure],
) -> &'static str {
    match outcome_of(recording, failures).map(|outcome| outcome.state) {
        Some(RecordingOutcomeState::Interrupted) => "interrupted",
        Some(RecordingOutcomeState::Failed) => "failed",
        None if recording.ended_epoch_ms.is_some() => "done",
        None => "active",
    }
}

fn truncate_for_table(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{}…", truncated.trim_end())
    } else {
        truncated
    }
}

fn parse_list_sort(value: &str) -> Result<ListSort> {
    match value {
        "started" => Ok(ListSort::Started),
        "name" => Ok(ListSort::Name),
        "events" => Ok(ListSort::Events),
        "size" => Ok(ListSort::Size),
        _ => bmux_error::bail!("unsupported recording list sort '{value}'"),
    }
}

fn parse_list_order(value: &str) -> Result<ListOrder> {
    match value {
        "asc" => Ok(ListOrder::Asc),
        "desc" => Ok(ListOrder::Desc),
        _ => bmux_error::bail!("unsupported recording list order '{value}'"),
    }
}

fn parse_list_status(value: &str) -> Result<ListStatus> {
    match value {
        "all" => Ok(ListStatus::All),
        "active" => Ok(ListStatus::Active),
        "done" => Ok(ListStatus::Done),
        _ => bmux_error::bail!("unsupported recording list status '{value}'"),
    }
}

const fn default_list_order(sort: ListSort) -> ListOrder {
    match sort {
        ListSort::Started => ListOrder::Desc,
        ListSort::Name | ListSort::Events | ListSort::Size => ListOrder::Asc,
    }
}

fn filter_recordings(
    recordings: Vec<RecordingSummary>,
    status: ListStatus,
    query: Option<&str>,
) -> Vec<RecordingSummary> {
    recordings
        .into_iter()
        .filter(|recording| match status {
            ListStatus::All => true,
            ListStatus::Active => recording.ended_epoch_ms.is_none(),
            ListStatus::Done => recording.ended_epoch_ms.is_some(),
        })
        .filter(|recording| query.is_none_or(|query| recording_matches_query(recording, query)))
        .collect()
}

fn recording_matches_query(recording: &RecordingSummary, query: &str) -> bool {
    let query = query.to_ascii_lowercase();
    recording.id.to_string().starts_with(&query)
        || recording
            .name
            .as_ref()
            .is_some_and(|name| name.to_ascii_lowercase().contains(&query))
}

fn sort_recordings(recordings: &mut [RecordingSummary], sort: ListSort, order: ListOrder) {
    match sort {
        ListSort::Started => recordings.sort_by_key(|recording| recording.started_epoch_ms),
        ListSort::Name => recordings.sort_by(|left, right| left.name.cmp(&right.name)),
        ListSort::Events => recordings.sort_by_key(|recording| recording.event_count),
        ListSort::Size => recordings.sort_by_key(|recording| recording.payload_bytes),
    }
    if order == ListOrder::Desc {
        recordings.reverse();
    }
}

async fn list_or_query_recordings(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
) -> Result<Vec<RecordingSummary>> {
    match state_client(host).list_recordings().await {
        Ok(recordings) => Ok(recordings.into_iter().map(Into::into).collect()),
        Err(_) => maintenance::list_recordings(&owner.recordings_root_for_command(context)?),
    }
}

async fn resolve_recording_summary(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    recording_id: &str,
) -> Result<RecordingSummary> {
    let recordings = list_or_query_recordings(owner, host, context).await?;
    let id = resolve_recording_id_prefix(recording_id, &recordings)?;
    recordings
        .into_iter()
        .find(|recording| recording.id == id)
        .ok_or_else(|| bmux_error::err!("recording '{recording_id}' not found after resolving id"))
}

/// The recording, if this bmux reads its format.
async fn resolve_supported_recording(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    recording_id: &str,
) -> Result<RecordingSummary> {
    let recording = resolve_recording_summary(owner, host, context, recording_id).await?;
    let directory = owner
        .recordings_root_for_command(context)?
        .join(recording.id.to_string());
    export::ensure_supported_manifest(&directory)?;
    Ok(recording)
}

/// A recording's events, and what of it is missing, for the user to read.
struct LoadedRecording {
    events: Vec<RecordingEventEnvelope>,
    damage: Vec<String>,
}

async fn load_recording_events(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    recording_id: &str,
) -> Result<Vec<RecordingEventEnvelope>> {
    Ok(load_recording(owner, host, context, recording_id)
        .await?
        .events)
}

async fn load_recording(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    recording_id: &str,
) -> Result<LoadedRecording> {
    let recordings = list_or_query_recordings(owner, host, context).await?;
    let id = resolve_recording_id_prefix(recording_id, &recordings)?;
    let recording_dir = owner
        .recordings_root_for_command(context)?
        .join(id.to_string());
    let manifest_path = recording_dir.join("manifest.json");
    let segments = if manifest_path.exists() {
        let manifest_bytes = std::fs::read(&manifest_path)
            .with_context(|| format!("failed reading manifest {}", manifest_path.display()))?;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)?;
        manifest["summary"]["segments"].as_array().map_or_else(
            || vec!["events_0.bin".to_string()],
            |arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect::<Vec<_>>()
            },
        )
    } else {
        vec!["events.bin".to_string()]
    };
    read_segments(&recording_dir, &segments)
}

fn read_segments(recording_dir: &Path, segments: &[String]) -> Result<LoadedRecording> {
    let mut events = Vec::new();
    let mut damage = Vec::new();
    for segment_name in segments {
        let segment_path = recording_dir.join(segment_name);
        if !segment_path.exists() {
            damage.push(format!(
                "a part of the recording, {segment_name}, is missing, and so is what happened then"
            ));
            continue;
        }
        let bytes = std::fs::read(&segment_path).with_context(|| {
            format!(
                "failed reading recording segment {}",
                segment_path.display()
            )
        })?;
        let result = read_frames(&bytes).map_err(|error| {
            bmux_error::err!(
                "failed parsing recording segment {}: {error}",
                segment_path.display()
            )
        })?;
        if result.bytes_remaining > 0 {
            damage.push(format!(
                "a part of the recording, {segment_name}, ends in the middle of an event: the \
                 recording is still running, or was cut short"
            ));
        }
        events.extend(result.frames);
    }
    Ok(LoadedRecording { events, damage })
}

fn resolve_recording_id_prefix(value: &str, recordings: &[RecordingSummary]) -> Result<Uuid> {
    let query = value.trim();
    if query.is_empty() {
        bmux_error::bail!("recording id/name cannot be empty");
    }
    if let Ok(id) = Uuid::parse_str(query)
        && recordings.iter().any(|recording| recording.id == id)
    {
        return Ok(id);
    }
    let exact_name_matches = recordings
        .iter()
        .filter_map(|recording| {
            recording
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(query))
                .then_some(recording.id)
        })
        .collect::<Vec<_>>();
    match exact_name_matches.as_slice() {
        [id] => return Ok(*id),
        [] => {}
        _ => bmux_error::bail!("recording name '{query}' is ambiguous"),
    }
    let normalized = query.to_ascii_lowercase();
    let mut seen = HashSet::new();
    let matches = recordings
        .iter()
        .filter_map(|recording| {
            let id_match = recording.id.to_string().starts_with(&normalized);
            let name_match = recording
                .name
                .as_ref()
                .is_some_and(|name| name.to_ascii_lowercase().starts_with(&normalized));
            (id_match || name_match)
                .then_some(recording.id)
                .filter(|id| seen.insert(*id))
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => bmux_error::bail!("no recording matches id/name '{value}'"),
        _ => bmux_error::bail!("recording id/name '{value}' is ambiguous"),
    }
}

fn confirm_delete_all_recordings() -> Result<bool> {
    if !switchy_process::stdin().is_terminal() {
        bmux_error::bail!("recording delete-all requires --yes in non-interactive mode");
    }
    switchy_process::println!("Delete all recordings? [y/N]");
    let mut answer = String::new();
    switchy_process::stdin().read_line(&mut answer)?;
    let trimmed = answer.trim().to_ascii_lowercase();
    Ok(trimmed == "y" || trimmed == "yes")
}

pub(crate) fn recording_event_kind_name(kind: RecordingEventKind) -> String {
    match kind {
        RecordingEventKind::PaneInputRaw => "pane_input_raw",
        RecordingEventKind::PaneOutputRaw => "pane_output_raw",
        RecordingEventKind::ProtocolReplyRaw => "protocol_reply_raw",
        RecordingEventKind::PaneImage => "pane_image",
        RecordingEventKind::ServerEvent => "server_event",
        RecordingEventKind::RequestStart => "request_start",
        RecordingEventKind::RequestDone => "request_done",
        RecordingEventKind::RequestError => "request_error",
        RecordingEventKind::Custom => "custom",
    }
    .to_string()
}

fn event_kinds_include_custom(kinds: &[RecordingEventKind]) -> bool {
    kinds.contains(&RecordingEventKind::Custom)
}

#[derive(Debug, Clone, serde::Serialize, Default)]
struct PerfTimingSummary {
    samples: usize,
    p50_ms: u64,
    p95_ms: u64,
    p99_ms: u64,
    max_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize, Default)]
struct PerfAnalysisReport {
    total_events: usize,
    custom_events: usize,
    /// Stable alias consumed by perf-audit tooling.
    perf_events: usize,
    counters: BTreeMap<String, u64>,
    timings_ms: BTreeMap<String, PerfTimingSummary>,
    attach_window_counters: BTreeMap<String, u64>,
    hints: Vec<String>,
    custom_events_captured: bool,
}

fn analyze_perf_events(
    events: &[RecordingEventEnvelope],
    custom_events_captured: bool,
) -> PerfAnalysisReport {
    let mut counters = BTreeMap::new();
    let mut timing_samples = BTreeMap::<String, Vec<u64>>::new();
    let mut attach_window_counters = BTreeMap::new();
    let mut custom_events = 0usize;
    for event in events {
        if let RecordingPayload::Custom {
            source,
            name,
            payload,
        } = &event.payload
        {
            if source != "bmux.perf" {
                continue;
            }
            custom_events = custom_events.saturating_add(1);
            *counters.entry(name.clone()).or_insert(0) += 1;
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload)
                && let Some(object) = value.as_object()
            {
                for (key, value) in object {
                    if name == "attach.window"
                        && key == "render_ms_samples"
                        && let Some(samples) = value.as_array()
                    {
                        timing_samples
                            .entry("render_ms_max".to_string())
                            .or_default()
                            .extend(samples.iter().filter_map(serde_json::Value::as_u64));
                        continue;
                    }
                    if let Some(count) = value.as_u64() {
                        *counters.entry(format!("{name}.{key}")).or_insert(0) += count;
                        if name == "attach.frame.trace" && key == "frame_render_ms" {
                            timing_samples
                                .entry("render_ms_max".to_string())
                                .or_default()
                                .push(count);
                        }
                        if name == "attach.window" {
                            attach_window_counters.insert(key.clone(), count);
                        }
                    }
                }
            }
        }
    }
    let mut hints = Vec::new();
    if !custom_events_captured {
        hints.push(
            "recording event kinds did not include custom; performance telemetry was not captured"
                .to_string(),
        );
    } else if custom_events == 0 {
        hints.push("no bmux.perf custom events were found".to_string());
    }
    let timings_ms = timing_samples
        .into_iter()
        .map(|(name, mut samples)| {
            samples.sort_unstable();
            let summary = PerfTimingSummary {
                samples: samples.len(),
                p50_ms: percentile_nearest_rank(&samples, 50),
                p95_ms: percentile_nearest_rank(&samples, 95),
                p99_ms: percentile_nearest_rank(&samples, 99),
                max_ms: samples.last().copied().unwrap_or(0),
            };
            (name, summary)
        })
        .collect();
    PerfAnalysisReport {
        total_events: events.len(),
        custom_events,
        perf_events: custom_events,
        counters,
        timings_ms,
        attach_window_counters,
        hints,
        custom_events_captured,
    }
}

fn percentile_nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = sorted.len().saturating_mul(percentile).saturating_add(99) / 100;
    sorted[rank.saturating_sub(1).min(sorted.len().saturating_sub(1))]
}

fn print_perf_analysis_text(report: &PerfAnalysisReport) {
    switchy_process::println!("recording perf analysis");
    switchy_process::println!(
        "events: total={} custom={}",
        report.total_events,
        report.custom_events
    );
    if !report.counters.is_empty() {
        switchy_process::println!("counters:");
        for (key, value) in &report.counters {
            switchy_process::println!("  {key}: {value}");
        }
    }
    if !report.hints.is_empty() {
        switchy_process::println!("hints:");
        for hint in &report.hints {
            switchy_process::println!("  - {hint}");
        }
    }
}

fn parse_replay_mode(value: &str) -> Result<ReplayMode> {
    match value {
        "watch" => Ok(ReplayMode::Watch),
        "interactive" => Ok(ReplayMode::Interactive),
        "verify" => Ok(ReplayMode::Verify),
        _ => bmux_error::bail!("unsupported recording replay mode '{value}'"),
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct VerifySmokeReport {
    result: VerifyResult,
    pass: bool,
    reason: String,
    compare_recording: Option<String>,
    ignored_kinds: Vec<String>,
    expected_output_len: Option<usize>,
    actual_output_len: Option<usize>,
    monotonic_timeline: bool,
    first_difference: Option<replay::Difference>,
    /// Compared recordings that do not hold all their panes wrote.
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum VerifyResult {
    Pass,
    Fail,
    Undecided,
}

impl VerifyResult {
    const fn word(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Undecided => "UNDECIDED",
        }
    }

    const fn exit_code(self) -> i32 {
        match self {
            Self::Pass => 0,
            Self::Fail => 1,
            Self::Undecided => EXIT_VERIFY_UNDECIDED,
        }
    }
}

/// Why `recording` may lack some of what its panes wrote.
fn incomplete(recording: &RecordingSummary, failures: &[RecordingFailure]) -> Option<String> {
    let name = recording
        .name
        .clone()
        .unwrap_or_else(|| recording.id.to_string());
    if let Some(outcome) = outcome_of(recording, failures) {
        return Some(format!(
            "recording '{name}' is not complete: {}",
            outcome.reason
        ));
    }
    recording
        .ended_epoch_ms
        .is_none()
        .then(|| format!("recording '{name}' is still running"))
}

/// What comparing `events` with `other` says. `warnings` name the recordings
/// that are not complete.
fn comparison_report(
    events: &[RecordingEventEnvelope],
    other: &[RecordingEventEnvelope],
    compare_recording: &str,
    ignored_kinds: Vec<String>,
    warnings: Vec<String>,
) -> VerifySmokeReport {
    let compared = replay::compare_output(events, other);
    let (result, reason) = if let Some(difference) = &compared.difference {
        (VerifyResult::Fail, difference.to_string())
    } else if compared.output_len == 0 {
        (
            VerifyResult::Undecided,
            "neither recording has pane output to compare".to_string(),
        )
    } else if !warnings.is_empty() {
        (
            VerifyResult::Undecided,
            "what was recorded is the same, but a recording is not complete".to_string(),
        )
    } else {
        (
            VerifyResult::Pass,
            "the panes wrote the same output".to_string(),
        )
    };
    VerifySmokeReport {
        result,
        pass: result == VerifyResult::Pass,
        reason,
        compare_recording: Some(compare_recording.to_string()),
        ignored_kinds,
        expected_output_len: Some(compared.output_len),
        actual_output_len: Some(compared.other_output_len),
        monotonic_timeline: is_monotonic(events) && is_monotonic(other),
        first_difference: compared.difference,
        warnings,
    }
}

async fn verify_recording_report(
    owner: &RecordingOwner,
    host: &PluginHostServices,
    context: &NativeCommandContext,
    recording_id: &str,
    compare_recording: Option<&str>,
    ignore: Option<&str>,
) -> Result<VerifySmokeReport> {
    let ignore_rules = parse_ignore_rules(ignore);
    // Before its events: a recording read while it ran may have ended since.
    let recording = resolve_supported_recording(owner, host, context, recording_id).await?;
    let baseline = load_recording_events(owner, host, context, recording_id).await?;
    let baseline_filtered = apply_ignore_rules(&baseline, &ignore_rules);
    if let Some(other_id) = compare_recording {
        let other_recording = resolve_supported_recording(owner, host, context, other_id).await?;
        let other = Box::pin(load_recording_events(owner, host, context, other_id)).await?;
        let other_filtered = apply_ignore_rules(&other, &ignore_rules);
        let failures = current_failures(host).await;
        let warnings = [&recording, &other_recording]
            .into_iter()
            .filter_map(|recording| incomplete(recording, &failures))
            .collect();
        return Ok(comparison_report(
            &baseline_filtered,
            &other_filtered,
            other_id,
            ignore_rules,
            warnings,
        ));
    }
    let monotonic = is_monotonic(&baseline_filtered);
    Ok(VerifySmokeReport {
        result: if monotonic {
            VerifyResult::Pass
        } else {
            VerifyResult::Fail
        },
        pass: monotonic,
        reason: if monotonic {
            "timeline integrity checks succeeded".to_string()
        } else {
            "non-monotonic sequence or timestamp ordering".to_string()
        },
        compare_recording: None,
        ignored_kinds: ignore_rules,
        expected_output_len: Some(expected_output_bytes(&baseline_filtered, None).len()),
        actual_output_len: None,
        monotonic_timeline: monotonic,
        first_difference: None,
        warnings: Vec::new(),
    })
}

fn is_monotonic(events: &[RecordingEventEnvelope]) -> bool {
    events
        .windows(2)
        .all(|pair| pair[1].seq > pair[0].seq && pair[1].mono_ns >= pair[0].mono_ns)
}

fn parse_ignore_rules(ignore: Option<&str>) -> Vec<String> {
    ignore.map_or_default(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
    })
}

fn apply_ignore_rules(
    events: &[RecordingEventEnvelope],
    ignore_rules: &[String],
) -> Vec<RecordingEventEnvelope> {
    if ignore_rules.is_empty() {
        return events.to_vec();
    }
    events
        .iter()
        .filter(|event| !ignore_rules.contains(&recording_event_kind_name(event.kind)))
        .cloned()
        .collect()
}

fn expected_output_bytes(events: &[RecordingEventEnvelope], min_mono_ns: Option<u64>) -> Vec<u8> {
    let mut output = Vec::new();
    for event in events {
        if let Some(min_mono_ns) = min_mono_ns
            && event.mono_ns < min_mono_ns
        {
            continue;
        }
        if matches!(event.kind, RecordingEventKind::PaneOutputRaw)
            && let RecordingPayload::Bytes { data } = &event.payload
        {
            output.extend_from_slice(data);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use recording_types::{RecordingJob, RecordingJobKind, RecordingJobStatus};

    fn job(id: Uuid, status: RecordingJobStatus) -> RecordingJob {
        RecordingJob {
            id,
            kind: RecordingJobKind::Cut,
            status,
            recording_id: None,
            recording_path: None,
            export_output_path: None,
            error: None,
        }
    }

    #[test]
    fn only_complete_recordings_of_the_same_output_pass() {
        let summary = |ended: Option<u64>| -> RecordingSummary {
            serde_json::from_value(serde_json::json!({
                "id": Uuid::nil(), "name": "demo", "capture_input": false,
                "started_epoch_ms": 1, "ended_epoch_ms": ended, "event_count": 1,
                "payload_bytes": 2, "path": "/nonexistent",
            }))
            .unwrap()
        };
        let output = |data: &str| {
            vec![RecordingEventEnvelope {
                seq: 1,
                mono_ns: 0,
                wall_epoch_ms: 0,
                session_id: None,
                pane_id: None,
                client_id: None,
                kind: RecordingEventKind::PaneOutputRaw,
                payload: RecordingPayload::Bytes {
                    data: data.as_bytes().to_vec(),
                },
            }]
        };
        let verify = |ended, other: &str| {
            let warnings = incomplete(&summary(ended), &[]).into_iter().collect();
            let report =
                comparison_report(&output("ok"), &output(other), "other", Vec::new(), warnings);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["result"], report.result.word());
            (
                report.result.word(),
                report.result.exit_code(),
                report.warnings,
            )
        };
        let running = vec!["recording 'demo' is still running".to_string()];
        assert_eq!(verify(Some(2), "ok"), ("PASS", 0, Vec::new()));
        assert_eq!(verify(None, "ok"), ("UNDECIDED", 2, running.clone()));
        assert_eq!(verify(None, "no"), ("FAIL", 1, running));
    }

    fn with_recording(mut job: RecordingJob) -> RecordingJob {
        job.recording_id = Some(Uuid::new_v4());
        job.recording_path = Some("/recordings/cut".to_string());
        job
    }

    #[switchy_async::test]
    async fn cut_wait_returns_once_recording_exists_while_export_keeps_running() {
        let id = Uuid::new_v4();
        let mut server = vec![
            job(id, RecordingJobStatus::Cutting),
            with_recording(job(id, RecordingJobStatus::CutCompleted)),
        ]
        .into_iter();
        let mut polls = 0;
        let settled = wait_for_cut_job(
            job(id, RecordingJobStatus::Queued),
            Duration::ZERO,
            Duration::from_secs(5),
            |job_id| {
                assert_eq!(job_id, id);
                polls += 1;
                // After the cut the server reports the export as running indefinitely.
                std::future::ready(Ok(Some(server.next().unwrap_or_else(|| {
                    let mut exporting = with_recording(job(id, RecordingJobStatus::Exporting));
                    exporting.export_output_path = Some("/gifs/cut.gif".to_string());
                    exporting
                }))))
            },
        )
        .await
        .expect("cut wait should settle on the created recording");
        assert_eq!(settled.status, RecordingJobStatus::CutCompleted);
        assert!(settled.recording_id.is_some());
        assert_eq!(polls, 2);
    }

    #[switchy_async::test]
    async fn cut_wait_settles_when_first_observed_status_is_exporting() {
        let id = Uuid::new_v4();
        let settled = wait_for_cut_job(
            job(id, RecordingJobStatus::Queued),
            Duration::ZERO,
            Duration::from_secs(5),
            |_| {
                std::future::ready(Ok(Some(with_recording(job(
                    id,
                    RecordingJobStatus::Exporting,
                )))))
            },
        )
        .await
        .expect("an exporting job already has its recording");
        assert_eq!(settled.status, RecordingJobStatus::Exporting);
    }

    #[switchy_async::test]
    async fn cut_wait_reports_cut_failure() {
        let id = Uuid::new_v4();
        let settled = wait_for_cut_job(
            job(id, RecordingJobStatus::Queued),
            Duration::ZERO,
            Duration::from_secs(5),
            |_| {
                let mut failed = job(id, RecordingJobStatus::Failed);
                failed.error = Some("no rolling data".to_string());
                std::future::ready(Ok(Some(failed)))
            },
        )
        .await
        .expect("a failed job is settled");
        assert_eq!(settled.status, RecordingJobStatus::Failed);
        assert!(settled.recording_id.is_none());
    }

    #[switchy_async::test]
    async fn cut_wait_times_out_instead_of_polling_forever() {
        let id = Uuid::new_v4();
        let error = wait_for_cut_job(
            job(id, RecordingJobStatus::Queued),
            Duration::from_millis(1),
            Duration::from_millis(20),
            |_| std::future::ready(Ok(Some(job(id, RecordingJobStatus::Cutting)))),
        )
        .await
        .expect_err("a cut that never produces a recording must time out");
        let message = error.to_string();
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains(&id.to_string()), "{message}");
    }

    #[switchy_async::test]
    async fn cut_wait_fails_when_job_disappears() {
        let id = Uuid::new_v4();
        let error = wait_for_cut_job(
            job(id, RecordingJobStatus::Queued),
            Duration::ZERO,
            Duration::from_secs(5),
            |_| std::future::ready(Ok(None)),
        )
        .await
        .expect_err("a vanished job is an explicit failure");
        assert!(error.to_string().contains("disappeared"), "{error}");
    }

    #[test]
    fn damaged_segments_are_told_of() {
        let dir = std::env::temp_dir().join(format!("bmux-damage-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let read = |segments: &[&str]| {
            let segments: Vec<String> = segments.iter().map(ToString::to_string).collect();
            read_segments(&dir, &segments).unwrap().damage
        };
        std::fs::write(dir.join("whole.bin"), []).unwrap();
        // A frame of 9 bytes, of which 2 were written.
        std::fs::write(dir.join("cut.bin"), [9, 0, 0, 0, 1, 2]).unwrap();
        assert_eq!(read(&["whole.bin"]), Vec::<String>::new());
        let damage = read(&["whole.bin", "cut.bin", "gone.bin"]);
        assert_eq!(damage.len(), 2, "{damage:?}");
        assert!(damage[0].contains("cut.bin, ends in the middle"));
        assert!(damage[1].contains("gone.bin, is missing"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_playbook_is_readable_by_its_user_alone() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("bmux-private-{}", Uuid::new_v4()));
        std::fs::write(&path, "an earlier, longer one").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        for _ in 0..2 {
            let mut file = crate::platform::create_private(&path).unwrap();
            file.write_all(b"new").unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn kinds_nothing_records_are_refused() {
        for kind in ["request-start", "request-done", "request_error"] {
            let error = parse_event_kind(kind).unwrap_err().to_string();
            assert!(error.contains("server-event"), "{error}");
        }
        for kind in all_recording_event_kinds() {
            assert!(kind.is_recorded());
        }
        assert!(parse_event_kind("server-event").is_ok());
    }
}
