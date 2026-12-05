//! The recording plugin's generated providers, run in both packaging modes
//! by `TestHost`: a manual recording is started, written through the real
//! bounded writer, stopped (joining the writer and durably publishing its
//! manifest), and its segments are read back from disk.
//!
//! The test host registers no recording configuration, so the plugin records
//! under the host's state directory, with rolling capture dormant.

use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_recording_plugin_api::{recording_commands, recording_state, recording_types};
use bmux_recording_protocol::{RecordingEventEnvelope, RecordingEventKind, RecordingPayload};

type Envelope = RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

const EVENTS: usize = 300;

fn read_events(summary: &recording_types::RecordingSummary) -> Vec<Envelope> {
    let directory = std::path::Path::new(&summary.path);
    let mut events = Vec::new();
    for segment in &summary.segments {
        let bytes = std::fs::read(directory.join(segment)).expect("read recording segment");
        let frames = bmux_recording_protocol::read_frames::<Envelope>(&bytes)
            .expect("parse recording segment");
        events.extend(frames.frames);
    }
    events
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_recording_is_written_durably_in_both_modes() {
    both_modes(|mode| async move {
        let host = TestHost::new(mode)
            .load(bmux_recording_plugin::plugin_crate())
            .await?;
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
            std::path::Path::new(&started.path).is_absolute(),
            "{mode:?}: recordings live under the host's directories"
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
            std::path::Path::new(&summary.path)
                .join("manifest.json")
                .is_file(),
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
        host.shutdown().await
    })
    .await
    .unwrap();
}
