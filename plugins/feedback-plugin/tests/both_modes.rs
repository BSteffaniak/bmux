//! The feedback plugin's server, run in both packaging modes by `TestHost`: a draft is opened
//! and submitted through the generated `feedback-commands` client, and the plugin's worker
//! starts a (fake) installed Bcode's session bridge as a plug-rt child process, records the
//! feedback there, answers the intake agent's `bmux.recording_timeline` call from the real
//! recording plugin's rolling-recording status (read through its typed services), and reports
//! the outcome as a notification.
//!
//! The fake Bcode is a small Python program speaking the bridge protocol on stdio (the plugin
//! test host already needs Python to package dynamic libraries). It logs every request it
//! receives, so the test can check what reached Bcode. Windows cannot execute a script, so
//! there the fake is `bcode.py` started by a `bcode.cmd` beside it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bcode_session_bridge::models::bcode_feedback_models::{
    Facet, FeedbackId, FeedbackItem, FeedbackStatus, TriageDispatch, TriageDispatchState,
    TriageOverrides, TriageState,
};
use bmux_feedback_plugin::declaration::provides::feedback_commands;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_recording_bridge::{RECORDING_PLUGIN_ID, RecordingBridge, SinkCell};
use bmux_recording_plugin_api::{RecordingPluginConfig, RollingRecordingSettings, recording_state};
use bmux_tab_bar_plugin_api::notifications::{self, NotificationError};
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use switchy_uuid::Uuid;

/// The id the fake Bcode gives every feedback item.
const ITEM: u64 = 7;
/// Longest the test waits for the worker; the fake answers at once.
use bmux_test_support::wait::HANG_GUARD as WAIT;

/// The fake installed Bcode: `bcode session-bridge --stdio`.
const FAKE_BCODE: &str = r#"#!/usr/bin/env python3
import json, sys

# `bcode` itself, or `bcode.py` started by `bcode.cmd` on Windows: either way `bcode.log`.
BASE = sys.argv[0][:-3] if sys.argv[0].endswith(".py") else sys.argv[0]
LOG, ITEM = BASE + ".log", BASE + ".item.json"

def write(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

if sys.argv[1:] != ["session-bridge", "--stdio"]:
    sys.exit(2)
with open(ITEM) as source:
    item = json.load(source)
for line in sys.stdin:
    with open(LOG, "a") as log:
        log.write(line)
    frame = json.loads(line)
    request = frame["request"]
    op = request["op"]
    if op == "hello":
        ok = {"kind": "hello", "version": 3, "bridge_versions": {"min": 1, "max": 3},
              "bcode_version": "fake"}
    elif op == "register_tools":
        ok = {"kind": "tools_registered", "tool_count": len(request["tools"]),
              "profile_count": 0}
    elif op == "feedback_submit":
        ok = {"kind": "feedback_submitted", "item": item,
              "intake": {"session_id": "intake", "turn_id": "turn"}}
    elif op == "feedback_get":
        ok = {"kind": "feedback", "item": item}
    elif op == "tool_result":
        ok = {"kind": "done"}
    else:
        write({"frame": "response", "id": frame["id"],
               "error": {"code": "unsupported_request", "message": op}})
        continue
    write({"frame": "response", "id": frame["id"], "ok": ok})
    if op == "feedback_submit":
        # The intake agent asks which span of the recording is available.
        write({"frame": "event", "event": {
            "event": "tool_invoke", "invocation_id": "call-1", "session_id": "intake",
            "tool_call_id": "model-call-1", "tool_name": "bmux.recording_timeline",
            "arguments_json": json.dumps({"feedback_id": "fb-%d" % item["id"]}),
            "deadline_ms": 60000}})
"#;

/// The item the fake Bcode records: triage started.
fn item(opened_epoch_ms: u64) -> FeedbackItem {
    FeedbackItem {
        id: FeedbackId(ITEM),
        app: "bmux".into(),
        text: "the pane froze".into(),
        facets: vec![Facet::new(
            "bmux.opened_epoch_ms",
            opened_epoch_ms.to_string(),
        )],
        created_at_ms: opened_epoch_ms,
        updated_at_ms: opened_epoch_ms,
        triage_state: TriageState::Pending,
        triage: None,
        status: FeedbackStatus::Open,
        status_change: None,
        links: Vec::new(),
        attachments: Vec::new(),
        triage_dispatch: Some(TriageDispatch {
            state: TriageDispatchState::Started,
            generation: 1,
            attempts: 1,
            requested_at_ms: opened_epoch_ms,
            updated_at_ms: opened_epoch_ms,
            next_attempt_at_ms: None,
            last_error: None,
            blocked_reason: None,
            session_id: Some("intake".into()),
            turn_id: Some("turn".into()),
        }),
        overrides: TriageOverrides::default(),
        answers: Vec::new(),
        history: Vec::new(),
        reporter: None,
        fingerprint: None,
        occurrence_summary: None,
        merged_into: None,
        suspected_regression: false,
        occurrences: Vec::new(),
    }
}

/// A fresh directory holding the fake Bcode.
fn fake_bcode(mode: Mode, opened_epoch_ms: u64) -> PathBuf {
    let directory = bmux_test_tmp::root().join(format!(
        "bmux-feedback-both-modes-{}-{mode:?}-{opened_epoch_ms}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).expect("create the fake Bcode's directory");
    #[cfg(windows)]
    let executable = {
        std::fs::write(directory.join("bcode.py"), FAKE_BCODE).expect("write the fake Bcode");
        let launcher = directory.join("bcode.cmd");
        std::fs::write(&launcher, "@python \"%~dp0bcode.py\" %*\r\n")
            .expect("write the fake Bcode's launcher");
        launcher
    };
    #[cfg(not(windows))]
    let executable = directory.join("bcode");
    #[cfg(not(windows))]
    std::fs::write(&executable, FAKE_BCODE).expect("write the fake Bcode");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
            .expect("make the fake Bcode executable");
    }
    std::fs::write(
        directory.join("bcode.item.json"),
        serde_json::to_vec(&item(opened_epoch_ms)).expect("encode the fake item"),
    )
    .expect("write the fake item");
    executable
}

/// The requests the fake Bcode received, in order.
fn requests(executable: &Path) -> Vec<serde_json::Value> {
    let log = std::fs::read_to_string(executable.with_extension("log")).unwrap_or_default();
    log.lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a logged request"))
        .map(|frame| frame["request"].clone())
        .collect()
}

/// Notifications the plugin raised, as `(title, body)`.
#[derive(Clone, Default)]
struct FakeNotifications {
    shown: Arc<Mutex<Vec<(String, String)>>>,
}

impl FakeNotifications {
    fn titles(&self) -> Vec<String> {
        self.shown
            .lock()
            .unwrap()
            .iter()
            .map(|(title, _)| title.clone())
            .collect()
    }
}

impl notifications::v1::Notifications for FakeNotifications {
    async fn notify(
        &self,
        _cx: &Call,
        title: String,
        body: Option<String>,
        _severity: Severity,
        _ttl_ms: Option<u64>,
    ) -> author::Result<Result<Uuid, NotificationError>> {
        self.shown
            .lock()
            .unwrap()
            .push((title, body.unwrap_or_default()));
        Ok(Ok(Uuid::new_v4()))
    }

    async fn dismiss(&self, _cx: &Call, _id: Uuid) -> author::Result<bool> {
        Ok(true)
    }
}

/// Poll `done` until it holds or [`WAIT`] passes.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) -> author::Result<()> {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > WAIT {
            return Err(author::Error::failed(format!(
                "timed out waiting for {what}"
            )));
        }
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_feedback_draft_is_opened_and_submitted_to_bcode_in_both_modes() {
    both_modes(|mode| async move {
        let opened_epoch_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let executable = fake_bcode(mode, opened_epoch_ms);
        let settings: bmux_toml::Value = bmux_toml::from_str(&format!(
            "runtime = \"installed\"\nbcode = {}\n",
            serde_json::to_string(&executable.display().to_string()).unwrap()
        ))
        .unwrap();
        let notices = FakeNotifications::default();
        // The host's recording configuration, as a server serves it to the recording plugin
        // through the bridge: no rolling recording.
        let recordings = executable.parent().unwrap();
        let bridge = RecordingBridge::new(
            serde_json::to_vec(&RecordingPluginConfig {
                recordings_dir: recordings.join("recordings"),
                rolling_recordings_dir: recordings.join("rolling"),
                rolling_segment_mb: 8,
                retention_days: 7,
                rolling_defaults: RollingRecordingSettings {
                    window_secs: 300,
                    event_kinds: Vec::new(),
                },
                rolling_auto_start: false,
                auto_export: false,
                auto_export_dir: None,
                auto_export_fps: 10,
                auto_export_scale_percent: 100,
                export: bmux_recording_plugin_api::RecordingExportSettings::default(),
                startup_recording: None,
            })
            .unwrap(),
            Arc::new(SinkCell::default()),
        );
        let host = TestHost::new(mode)
            .host_port_for(
                RECORDING_PLUGIN_ID,
                bmux_recording_bridge::bridge_binder(bridge),
            )
            .settings("bmux.feedback", settings)
            .fake::<dyn notifications::v1::Notifications, _>(notices.clone())?
            .load(bmux_recording_plugin::plugin_crate())
            .await?
            .load(bmux_feedback_plugin::plugin_crate())
            .await?;

        let feedback = host.client::<feedback_commands::v1::Client>();
        let draft = feedback
            .begin(
                opened_epoch_ms,
                vec![feedback_commands::Facet {
                    key: "bmux.pane_name".into(),
                    value: "editor".into(),
                    sensitive: false,
                }],
            )
            .await?;
        assert!(
            feedback.submit(draft, "the pane froze".into()).await?,
            "{mode:?}: the draft is known"
        );

        eventually("the outcome notice", || {
            notices
                .titles()
                .iter()
                .any(|title| title == "Feedback fb-7 saved · triage running")
        })
        .await
        .map_err(|error| {
            author::Error::failed(format!("{error}: {:?}", notices.shown.lock().unwrap()))
        })?;
        eventually("the tool answer", || {
            requests(&executable)
                .iter()
                .any(|request| request["op"] == "tool_result")
        })
        .await?;
        assert_eq!(
            notices.titles()[0],
            "Sending feedback…",
            "{mode:?}: sending is shown first"
        );

        let requests = requests(&executable);
        let ops: Vec<&str> = requests
            .iter()
            .map(|request| request["op"].as_str().unwrap())
            .collect();
        assert_eq!(
            ops,
            [
                "hello",
                "register_tools",
                "feedback_submit",
                "feedback_get",
                "tool_result"
            ],
            "{mode:?}"
        );
        let tools: Vec<&str> = requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(tools, ["bmux.recording_timeline", "bmux.capture_recording"]);

        // The text and the draft's facts reached Bcode, with the moment it was opened.
        let submitted = &requests[2];
        assert_eq!(submitted["item"]["app"], "bmux");
        assert_eq!(submitted["item"]["text"], "the pane froze");
        assert_eq!(submitted["claim"], true);
        let facets = submitted["item"]["facets"].as_array().unwrap();
        assert_eq!(facets[0]["key"], "bmux.opened_epoch_ms");
        assert_eq!(facets[0]["value"], opened_epoch_ms.to_string());
        assert!(
            facets
                .iter()
                .any(|facet| facet["key"] == "bmux.pane_name" && facet["value"] == "editor"),
            "{mode:?}: {facets:?}"
        );

        // The timeline came from the recording plugin's rolling recording.
        let answer = &requests[4];
        assert_eq!(answer["invocation_id"], "call-1");
        assert_eq!(answer["outcome"]["status"], "completed", "{answer}");
        let timeline: serde_json::Value =
            serde_json::from_str(answer["outcome"]["content"].as_str().unwrap()).unwrap();
        assert_eq!(timeline["feedback_id"], "fb-7");
        assert_eq!(timeline["opened_epoch_ms"], opened_epoch_ms);
        // The test host configures no rolling recording, and the recording plugin says so.
        assert_eq!(
            timeline["recording"],
            serde_json::json!({
                "available": false,
                "reason": "bmux's rolling recording is off, so there is nothing to capture",
            }),
            "{mode:?}"
        );
        let rolling = host
            .client::<recording_state::v1::Client>()
            .rolling_status()
            .await?;
        assert!(!rolling.available);

        // A discarded draft is forgotten; an unknown one is reported.
        let discarded = feedback.begin(opened_epoch_ms, Vec::new()).await?;
        assert!(feedback.discard(discarded).await?);
        assert!(!feedback.discard(discarded).await?);

        host.shutdown().await?;
        let _ = std::fs::remove_dir_all(executable.parent().unwrap());
        Ok(())
    })
    .await
    .unwrap();
}
