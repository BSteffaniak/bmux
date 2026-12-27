//! A client that records, and what its recordings must still hold after the server that wrote them
//! is gone.

use std::{path::Path, sync::Arc as StdArc, time::Duration};

use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_plugin::ActivationBinder;
use bmux_recording_bootstrap::recording_plugin_config;
use bmux_recording_bridge::{RecordingBridge, SinkCell, bridge_binder, producer_binder};
use bmux_recording_plugin_api::{
    recording_commands, recording_state,
    recording_types::{RecordingEventKind, RecordingSummary},
};
use bmux_recording_protocol::{RecordingEventEnvelope, RecordingPayload};
use bmux_server::rolling_recording_settings_from_config;
use sim_support::invariants::checked;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::Ordering};
use switchy_time::Instant;
use switchy_uuid::Uuid;

use crate::{
    Connected, Invariant, Machine, connect, one_in_of,
    panes::{Lost, lost},
};

/// The time within which an event that was answered is on the disk, whatever happens after it: the
/// second a writer collects events for, and time to write them.
const WRITTEN_WITHIN: Duration = Duration::from_secs(2);
const SOURCE: &str = "simulation";

/// What the host offers the plugins that record.
pub struct Ports {
    pub bridge: StdArc<ActivationBinder>,
    pub producer: StdArc<ActivationBinder>,
}

/// The ports a server offers, with the recording settings it has by default.
pub fn ports() -> Result<Ports, String> {
    let config = BmuxConfig::default();
    let settings = recording_plugin_config(
        &config,
        &ConfigPaths::default(),
        false,
        &rolling_recording_settings_from_config(&config),
        None,
    );
    let settings = serde_json::to_vec(&settings).map_err(|error| error.to_string())?;
    let sink = Arc::new(SinkCell::default());
    Ok(Ports {
        bridge: bridge_binder(RecordingBridge::new(settings, sink.clone())),
        producer: producer_binder(sink),
    })
}

/// A number below `bound` for the recorder, drawn apart from the rest of the workload.
fn draw(bound: u64) -> u64 {
    crate::draw_from("server_recordings", bound)
}

fn one_in(n: u64) -> bool {
    one_in_of("server_recordings", n)
}

/// An event sent into a recording.
#[derive(Debug, Clone)]
struct Event {
    text: String,
    /// When it was answered, if it was.
    answered: Option<Instant>,
}

/// A recording whose start was answered.
#[derive(Debug, Clone)]
struct Recording {
    id: Uuid,
    /// Where its files are.
    path: String,
    /// [`Machine::downs`] of the server that wrote it.
    downs: u64,
    events: Vec<Event>,
    /// Whether stopping it was answered.
    stopped: bool,
}

/// The recordings of a machine's client.
#[derive(Default)]
pub struct Recordings {
    kept: Mutex<Vec<Recording>>,
    /// When each server went down, and whether it was asked to and did.
    ended: Mutex<Vec<(Instant, bool)>>,
}

impl Recordings {
    fn kept(&self) -> MutexGuard<'_, Vec<Recording>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ended(&self) -> MutexGuard<'_, Vec<(Instant, bool)>> {
        self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The server goes down now.
    pub fn goes_down(&self) {
        self.ended().push((Instant::now(), false));
    }

    /// The server that went down last was asked to, and stopped.
    pub fn stopped(&self) {
        if let Some((_, stopped)) = self.ended().last_mut() {
            *stopped = true;
        }
    }

    fn last(&self, id: Uuid, change: impl FnOnce(&mut Recording)) {
        if let Some(recording) = self.kept().iter_mut().find(|kept| kept.id == id) {
            change(recording);
        }
    }
}

/// The texts of the client's events in the recording at `path`, in order.
fn read(path: &Path, segments: &[String]) -> Result<Vec<String>, String> {
    let mut texts = Vec::new();
    for segment in segments {
        let bytes = switchy_fs::sync::read(path.join(segment))
            .map_err(|error| format!("{segment}: {error}"))?;
        let mut rest = bytes.as_slice();
        while let Some((length, after)) = rest.split_first_chunk::<4>() {
            let length = u32::from_le_bytes(*length) as usize;
            let Some((frame, after)) = after.split_at_checked(length) else {
                return Err(format!("{segment} ends within an event"));
            };
            let event: RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode> =
                bmux_codec::from_bytes(frame).map_err(|error| format!("{segment}: {error}"))?;
            if let RecordingPayload::Custom {
                source, payload, ..
            } = event.payload
                && source == SOURCE
            {
                texts.push(String::from_utf8_lossy(&payload).into_owned());
            }
            rest = after;
        }
        if !rest.is_empty() {
            return Err(format!("{segment} ends within an event"));
        }
    }
    Ok(texts)
}

/// Whether `recording`, which nothing writes any more, holds what it must.
fn holds(
    recording: &Recording,
    now: &RecordingSummary,
    ended: Option<(Instant, bool)>,
) -> Result<(), String> {
    if now.ended_epoch_ms.is_none() {
        return Err("has not ended, and its server has".to_owned());
    }
    let manifest =
        switchy_fs::sync::read_to_string(Path::new(&recording.path).join("manifest.json"))
            .map_err(|error| format!("has no manifest: {error}"))?;
    if manifest.contains("panicked") {
        return Err(format!(
            "was finished by a server that was dead: {manifest}"
        ));
    }
    let held = read(Path::new(&recording.path), &now.segments)?;
    let whole = recording.stopped || ended.is_some_and(|(_, stopped)| stopped);
    let mut held = held.iter().peekable();
    let mut missing: Option<&Event> = None;
    for event in &recording.events {
        if held.next_if(|text| **text == event.text).is_some() {
            if let Some(missing) = missing {
                return Err(format!(
                    "holds {:?} and not the earlier {:?}",
                    event.text, missing.text
                ));
            }
            continue;
        }
        let Some(answered) = event.answered else {
            continue;
        };
        let written =
            ended.is_some_and(|(at, _)| at.saturating_duration_since(answered) > WRITTEN_WITHIN);
        if whole || written {
            return Err(format!("lacks {:?} (whole: {whole})", event.text));
        }
        missing.get_or_insert(event);
    }
    held.next().map_or(Ok(()), |other| {
        Err(format!("holds {other:?}, which was not sent then"))
    })
}

/// Whether a server that just started has the recordings of those before it: invariant 12.
pub async fn check_kept(machine: &Machine) {
    let downs = machine.downs.load(Ordering::SeqCst);
    let kept = machine.recordings.kept().clone();
    if kept.is_empty() {
        return;
    }
    let Some(mut current) = connect(machine, "archivist").await else {
        return;
    };
    checked(Invariant::Recorded);
    let listed = match recording_state::client::list_recordings(&mut current.client).await {
        Ok(listed) => listed,
        Err(error) => {
            lost(
                machine,
                Invariant::Recorded,
                &current,
                "listing recordings",
                error,
            );
            return;
        }
    };
    for recording in kept.iter().filter(|recording| recording.downs < downs) {
        let ended = usize::try_from(recording.downs)
            .ok()
            .and_then(|server| machine.recordings.ended().get(server).copied());
        let found = listed.iter().find(|listed| listed.id == recording.id);
        let judged = found.map_or_else(
            || Err("is not listed".to_owned()),
            |found| holds(recording, found, ended),
        );
        if let Err(wrong) = judged {
            machine.fail(
                Invariant::Recorded,
                format!("recording {} {wrong}", recording.id),
            );
        }
    }
}

/// One client that makes `count` recordings and writes events into each.
pub async fn client(machine: Arc<Machine>, count: u64) {
    let mut connection: Option<Connected> = None;
    let mut number = 0;
    while number < count {
        let mut current = match connection.take() {
            Some(current) => current,
            None => match connect(&machine, "recorder").await {
                Some(connected) => connected,
                None => return,
            },
        };
        match record(&machine, &mut current, number).await {
            Ok(()) => connection = Some(current),
            Err(Lost::Server) => {}
            Err(Lost::Violated) => return,
        }
        number += 1;
    }
}

fn done<T, R: std::fmt::Debug, E: std::fmt::Debug>(
    machine: &Machine,
    current: &Connected,
    what: &str,
    answer: Result<Result<T, R>, E>,
) -> Result<T, Lost> {
    match answer {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(refused)) => Err(lost(machine, Invariant::Recorded, current, what, refused)),
        Err(error) => Err(lost(machine, Invariant::Recorded, current, what, error)),
    }
}

/// Start a recording, write some events into it, and stop it: invariant 12.
async fn record(machine: &Machine, current: &mut Connected, number: u64) -> Result<(), Lost> {
    checked(Invariant::Recorded);
    let answer = recording_commands::client::start(
        &mut current.client,
        None,
        false,
        Some(format!("recording-{number}")),
        None,
        Some(vec![
            RecordingEventKind::PaneOutputRaw,
            RecordingEventKind::Custom,
        ]),
    )
    .await;
    let started = done(machine, current, "starting a recording", answer)?;
    let id = started.id;
    machine.recordings.kept().push(Recording {
        id,
        path: started.path,
        downs: current.downs,
        events: Vec::new(),
        stopped: false,
    });
    for event in 0..=draw(8) {
        let text = format!("{number}:{event}");
        machine.recordings.last(id, |recording| {
            recording.events.push(Event {
                text: text.clone(),
                answered: None,
            });
        });
        let answer = recording_commands::client::write_custom_event(
            &mut current.client,
            None,
            None,
            SOURCE.to_owned(),
            "event".to_owned(),
            text.into_bytes(),
        )
        .await;
        done(machine, current, "recording an event", answer)?;
        machine.recordings.last(id, |recording| {
            if let Some(event) = recording.events.last_mut() {
                event.answered = Some(Instant::now());
            }
        });
        // Sometimes long enough for its writer to have written it.
        let pause = if one_in(6) { 3_000 } else { 60 };
        switchy_async::time::sleep(Duration::from_millis(draw(pause))).await;
    }
    if one_in(2) {
        // Left open, as recordings are: a crash now finds events that were answered long before.
        switchy_async::time::sleep(Duration::from_millis(draw(10_000))).await;
    }
    let answer = recording_commands::client::stop(&mut current.client, Some(id)).await;
    done(machine, current, "stopping a recording", answer)?;
    machine
        .recordings
        .last(id, |recording| recording.stopped = true);
    let listed = recording_state::client::list_recordings(&mut current.client)
        .await
        .map_err(|error| {
            lost(
                machine,
                Invariant::Recorded,
                current,
                "listing recordings",
                error,
            )
        })?;
    let recording = machine.recordings.kept().last().cloned();
    let (Some(recording), Some(found)) = (recording, listed.iter().find(|listed| listed.id == id))
    else {
        return Err(lost(
            machine,
            Invariant::Recorded,
            current,
            "finding a recording",
            listed,
        ));
    };
    holds(&recording, found, None).map_err(|wrong| {
        lost(
            machine,
            Invariant::Recorded,
            current,
            "a stopped recording",
            wrong,
        )
    })
}
