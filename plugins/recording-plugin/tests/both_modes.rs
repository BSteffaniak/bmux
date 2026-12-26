//! The recording plugin's generated providers, run in both packaging modes
//! by `TestHost`, with the host's recording configuration and producer sink
//! reached through the recording bridge the host offers `bmux.recording`
//! alone as a host port: the bridge itself when bundled, its plug-rt
//! service when dynamic.
//!
//! The test plays the host's producers (pane output and input, as the pane
//! runtime writes them) through the sink slot the bridge installs into, so
//! the dynamic path crosses plug-rt exactly as a server's pane output does.
//! The real-session path is covered by the CLI's dynamic recording test.

use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_recording_bridge::{RECORDING_PLUGIN_ID, RecordingBridge, SinkCell};
use bmux_recording_plugin_api::{
    RecordingPluginConfig, RollingRecordingSettings, recording_commands, recording_state,
    recording_types,
};
use bmux_recording_protocol::{RecordingEventEnvelope, RecordingEventKind, RecordingPayload};
use bmux_recording_runtime::{RecordMeta, RecordingSink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Envelope = RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

const EVENTS: usize = 300;

fn read_segments(directory: &Path, segments: &[String]) -> Vec<Envelope> {
    let mut events = Vec::new();
    for segment in segments {
        let bytes = std::fs::read(directory.join(segment)).expect("read recording segment");
        let frames = bmux_recording_protocol::read_frames::<Envelope>(&bytes)
            .expect("parse recording segment");
        events.extend(frames.frames);
    }
    events
}

fn read_events(summary: &recording_types::RecordingSummary) -> Vec<Envelope> {
    read_segments(Path::new(&summary.path), &summary.segments)
}

fn output(events: &[Envelope], session: switchy_uuid::Uuid) -> Vec<u8> {
    events
        .iter()
        .filter(|event| {
            event.kind == RecordingEventKind::PaneOutputRaw && event.session_id == Some(session)
        })
        .flat_map(|event| match &event.payload {
            RecordingPayload::Bytes { data } => data.clone(),
            other => panic!("pane output carries bytes, not {other:?}"),
        })
        .collect()
}

/// A fresh directory for one host's recordings, private to the user: the plugin
/// refuses to create its recording directories under a parent others may write,
/// as a directory under a shared `BMUX_TEST_TMP_ROOT` is on Windows when it only
/// inherits that root's ACL.
fn recordings_root(mode: Mode) -> PathBuf {
    let dir = bmux_test_tmp::root().join(format!(
        "bmux-recording-both-modes-{mode:?}-{}-{}",
        std::process::id(),
        switchy_uuid::Uuid::new_v4()
    ));
    bmux_test_tmp::create_private_dir(&dir).unwrap();
    dir
}

/// The host composition's configuration: rolling capture of pane output,
/// started on activation.
fn config(root: &Path) -> RecordingPluginConfig {
    RecordingPluginConfig {
        recordings_dir: root.join("recordings"),
        rolling_recordings_dir: root.join("rolling"),
        rolling_segment_mb: 8,
        retention_days: 7,
        rolling_defaults: RollingRecordingSettings {
            window_secs: 300,
            event_kinds: vec![RecordingEventKind::PaneOutputRaw],
        },
        rolling_auto_start: true,
        auto_export: false,
        auto_export_dir: None,
        auto_export_fps: 10,
        auto_export_scale_percent: 100,
        export: bmux_recording_plugin_api::RecordingExportSettings::default(),
        startup_recording: None,
    }
}

async fn host(mode: Mode, root: &Path) -> bmux_plugin_test::Result<(TestHost, Arc<SinkCell>)> {
    let slot = Arc::new(SinkCell::default());
    let bridge = RecordingBridge::new(serde_json::to_vec(&config(root)).unwrap(), slot.clone());
    let host = TestHost::new(mode)
        .host_port_for(
            RECORDING_PLUGIN_ID,
            bmux_recording_bridge::bridge_binder(bridge),
        )
        .load(bmux_recording_plugin::plugin_crate())
        .await?;
    Ok((host, slot))
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_recording_is_written_durably_in_both_modes() {
    both_modes(|mode| async move {
        let root = recordings_root(mode);
        let (host, _slot) = host(mode, &root).await?;
        let commands = host.client::<recording_commands::v3::Client>();
        let state = host.client::<recording_state::v1::Client>();

        let started = commands
            .start(
                None,
                false,
                Some(format!("both-modes-{mode:?}")),
                None,
                Some(vec![recording_types::RecordingEventKind::Custom]),
            )
            .await?
            .expect("recording starts");
        assert!(
            Path::new(&started.path).starts_with(root.join("recordings")),
            "{mode:?}: recordings live where the host configured them"
        );
        let status = state.status().await?;
        assert_eq!(status.active.map(|active| active.id), Some(started.id));

        for index in 0..EVENTS {
            commands
                .write_custom_event(
                    None,
                    None,
                    "both-modes".into(),
                    format!("event-{index}"),
                    index.to_le_bytes().to_vec(),
                )
                .await?
                .expect("custom event accepted");
        }

        let stopped = commands
            .stop(Some(started.id))
            .await?
            .expect("recording stops");
        assert_eq!(stopped, started.id);
        assert!(state.status().await?.active.is_none());

        let summary = state
            .list_recordings()
            .await?
            .into_iter()
            .find(|recording| recording.id == started.id)
            .expect("stopped recording is listed");
        assert_eq!(summary.event_count, EVENTS as u64, "{mode:?}");
        assert!(summary.ended_epoch_ms.is_some());
        assert!(
            Path::new(&summary.path).join("manifest.json").is_file(),
            "{mode:?}: stop publishes the manifest"
        );

        // Every event reached disk, in order, with its payload.
        let events = read_events(&summary);
        let custom: Vec<_> = events
            .iter()
            .filter(|event| event.kind == RecordingEventKind::Custom)
            .collect();
        assert_eq!(custom.len(), EVENTS, "{mode:?}");
        assert!(custom.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        for (index, event) in custom.iter().enumerate() {
            let RecordingPayload::Custom {
                source,
                name,
                payload,
            } = &event.payload
            else {
                panic!("{mode:?}: event {index} is not a custom payload");
            };
            assert_eq!(source, "both-modes");
            assert_eq!(name, &format!("event-{index}"));
            assert_eq!(payload, &index.to_le_bytes().to_vec());
        }

        // Nothing is recording now: a custom event has no recording to join.
        assert!(
            commands
                .write_custom_event(None, None, "both-modes".into(), "late".into(), Vec::new())
                .await?
                .is_err()
        );
        assert_eq!(commands.delete(started.id).await?, Ok(started.id));
        assert!(
            state
                .list_recordings()
                .await?
                .iter()
                .all(|recording| recording.id != started.id)
        );
        assert!(matches!(mode, Mode::Bundled | Mode::Dylib));
        host.shutdown().await?;
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    })
    .await
    .unwrap();
}

/// The host's pane output reaches the plugin's recordings in both modes: the
/// rolling recording the configuration auto-starts keeps all of it, a manual
/// recording started later keeps exactly what follows its start (its
/// interest applies before `start` returns), and stopping it first takes in
/// everything the host produced before the call.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_pane_output_reaches_rolling_and_manual_recordings_in_both_modes() {
    both_modes(|mode| async move {
        let root = recordings_root(mode);
        let (host, slot) = host(mode, &root).await?;
        let commands = host.client::<recording_commands::v3::Client>();
        let state = host.client::<recording_state::v1::Client>();

        // Rolling capture runs as configured.
        let rolling = state.rolling_status().await?;
        assert!(rolling.available, "{mode:?}");
        assert_eq!(rolling.rolling_window_secs, Some(300));
        let rolling_recording = rolling.active.expect("rolling capture auto-starts");
        assert!(Path::new(&rolling_recording.path).starts_with(root.join("rolling")));

        let session = switchy_uuid::Uuid::new_v4();
        let other_session = switchy_uuid::Uuid::new_v4();
        let meta = |session| RecordMeta {
            session_id: Some(session),
            pane_id: Some(switchy_uuid::Uuid::from_u128(7)),
            client_id: None,
        };
        // The pane runtime's producer: the host's sink, called from its own
        // threads, copying output only when something keeps it.
        let produce = |session, range: std::ops::Range<usize>| {
            let slot = slot.clone();
            std::thread::spawn(move || {
                for index in range {
                    let kind = RecordingEventKind::PaneOutputRaw;
                    assert!(
                        slot.accepts(kind, meta(session)),
                        "rolling keeps pane output"
                    );
                    slot.record(
                        kind,
                        RecordingPayload::Bytes {
                            data: format!("line {index}\n").into_bytes(),
                        },
                        meta(session),
                    );
                }
            })
            .join()
            .unwrap();
        };
        let expected = |range: std::ops::Range<usize>| -> Vec<u8> {
            range
                .flat_map(|index| format!("line {index}\n").into_bytes())
                .collect()
        };
        produce(session, 0..200);
        produce(other_session, 0..10);

        let manual = commands
            .start(
                Some(session),
                true,
                Some(format!("pane-output-{mode:?}")),
                None,
                Some(vec![
                    recording_types::RecordingEventKind::PaneOutputRaw,
                    recording_types::RecordingEventKind::PaneInputRaw,
                ]),
            )
            .await?
            .expect("manual recording starts");
        produce(session, 200..1200);
        produce(other_session, 10..20);
        // Pane input, checked as the pane runtime acknowledges human input:
        // it reports the manual recording's own enqueue result.
        let checked = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                slot.record_checked(
                    RecordingEventKind::PaneInputRaw,
                    RecordingPayload::Bytes {
                        data: b"typed".to_vec(),
                    },
                    meta(session),
                )
            })
            .join()
            .unwrap()
        };
        assert_eq!(checked, Ok(()), "{mode:?}");

        commands
            .stop(Some(manual.id))
            .await?
            .expect("manual recording stops");
        let summary = state
            .list_recordings()
            .await?
            .into_iter()
            .find(|recording| recording.id == manual.id)
            .expect("listed");
        let events = read_events(&summary);
        assert_eq!(output(&events, session), expected(200..1200), "{mode:?}");
        assert!(output(&events, other_session).is_empty(), "session filter");
        assert!(events.iter().any(|event| {
            event.kind == RecordingEventKind::PaneInputRaw
                && event.payload
                    == RecordingPayload::Bytes {
                        data: b"typed".to_vec(),
                    }
        }));
        // Ordered as produced.
        assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));

        // Nothing keeps input now: the rolling recording does not capture it.
        assert!(!slot.accepts(RecordingEventKind::PaneInputRaw, meta(session)));

        // A cut has everything the host produced before it was asked for, queued or not.
        produce(session, 1200..1210);
        let cut = commands
            .cut(None, None, None, None, None)
            .await?
            .expect("the rolling recording is cut");
        assert_eq!(
            output(&read_events(&cut), session),
            expected(0..1210),
            "{mode:?}"
        );
        produce(session, 1210..1220);
        let mut job = commands
            .queue_cut(None, None, None, None, None, None)
            .await?;
        while job.status != recording_types::RecordingJobStatus::Completed {
            assert_eq!(job.error, None, "{mode:?}");
            switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
            job = state.job_status(job.id).await?.expect("the job is kept");
        }
        let queued = job.recording_id.expect("the job names its recording");
        let queued = state
            .list_recordings()
            .await?
            .into_iter()
            .find(|recording| recording.id == queued)
            .expect("listed");
        assert_eq!(
            output(&read_events(&queued), session),
            expected(0..1220),
            "{mode:?}"
        );

        let rolling_id = commands
            .rolling_stop()
            .await?
            .expect("rolling recording stops");
        assert_eq!(rolling_id, rolling_recording.id);
        let directory = Path::new(&rolling_recording.path);
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("manifest.json")).unwrap())
                .unwrap();
        let segments: Vec<String> =
            serde_json::from_value(manifest["summary"]["segments"].clone()).unwrap();
        let rolled = read_segments(directory, &segments);
        assert_eq!(output(&rolled, session), expected(0..1220), "{mode:?}");
        assert_eq!(
            output(&rolled, other_session),
            expected(0..20),
            "rolling keeps every session"
        );
        // Nothing records any more: the producer copies nothing.
        assert!(!slot.accepts(RecordingEventKind::PaneOutputRaw, meta(session)));

        host.shutdown().await?;
        // Deactivation withdrew the plugin's sink.
        assert!(slot.current().is_none(), "{mode:?}");
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    })
    .await
    .unwrap();
}

/// Panes that never stop printing do not hold a cut up: it waits for what came before it only.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_is_made_while_output_never_stops_in_both_modes() {
    both_modes(|mode| async move {
        let root = recordings_root(mode);
        let (host, slot) = host(mode, &root).await?;
        let commands = host.client::<recording_commands::v3::Client>();
        let state = host.client::<recording_state::v1::Client>();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let panes = (0..4)
            .map(|_| {
                let (slot, stop) = (slot.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        slot.record(
                            RecordingEventKind::PaneOutputRaw,
                            RecordingPayload::Bytes {
                                data: vec![b'y'; 1024],
                            },
                            RecordMeta::default(),
                        );
                    }
                })
            })
            .collect::<Vec<_>>();
        switchy_async::time::sleep(std::time::Duration::from_millis(200)).await;
        let cut = switchy_async::time::timeout(std::time::Duration::from_secs(20), async {
            let mut job = commands
                .queue_cut(Some(1), None, None, None, None, None)
                .await?;
            while job.recording_id.is_none() {
                assert_eq!(job.error, None, "{mode:?}");
                switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
                job = state.job_status(job.id).await?.expect("the job is kept");
            }
            bmux_plugin_test::Result::Ok(())
        })
        .await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for pane in panes {
            pane.join().unwrap();
        }
        cut.expect("the cut does not wait for the output to stop")?;
        host.shutdown().await?;
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    })
    .await
    .unwrap();
}
