//! A plugin's command, run in one attached client on behalf of a command line there
//! (`clients-run-v1`). The client is asked by what is kept for it alone, and says when it took it.

use std::collections::BTreeMap;
use std::time::Duration;

use bmux_clients_plugin_api::clients_run_v1;
use bmux_clients_plugin_api::clients_run_wanted_v1::{self, Request, Wanted};
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_plugin_sdk::WireEventSink;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::rt::time;
use bmux_session_models::SessionId;
use switchy_async::sync::oneshot;
use switchy_thread::sync::{Arc, Mutex, PoisonError};
use switchy_uuid::Uuid;

use crate::{ClientsPlugin, target};

/// Windows from before they could be asked say nothing.
const NO_ANSWER: &str = "The window did not answer. If it is older than the bmux server, open it \
                         again to use this part. Its session goes on.";
/// A client looks at what it is sent between two frames, or it is stuck.
const PATIENCE: Duration = Duration::from_secs(3);

const UNREACHABLE: &str = "this server cannot reach its attached clients";

#[derive(Default)]
pub struct Runs(Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    sink: Option<Arc<dyn WireEventSink>>,
    last: u64,
    /// Those not taken yet, each with the client that is to take it.
    requests: BTreeMap<u64, (Uuid, oneshot::Sender<()>)>,
}

impl Runs {
    fn waiting(&self) -> switchy_thread::sync::MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reach clients through `sink` from now on.
    pub fn reach(&self, sink: Option<Arc<dyn WireEventSink>>) {
        let mut waiting = self.waiting();
        waiting.sink = sink;
        // A client that stays while this plugin is replaced must not take a new request for one
        // that it knows.
        let now = switchy_time::now().duration_since(std::time::UNIX_EPOCH);
        waiting.last = now.map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or_default()
        });
    }

    fn ask(
        &self,
        client: Uuid,
        plugin_id: String,
        command: String,
        arguments: Vec<String>,
    ) -> Result<(u64, oneshot::Receiver<()>), String> {
        // Sent under the lock: what is kept for a client must be the newest.
        let mut waiting = self.waiting();
        waiting.last += 1;
        let number = waiting.last;
        let request = Request {
            number,
            plugin_id,
            command,
            arguments,
        };
        send(&waiting, client, Some(request))?;
        let (took, taken) = oneshot::channel();
        waiting.requests.insert(number, (client, took));
        drop(waiting);
        Ok((number, taken))
    }

    /// The request was taken. Its number went to the client that was asked, and to no other.
    fn taken(&self, number: u64) {
        let mut waiting = self.waiting();
        if let Some((client, took)) = waiting.requests.remove(&number) {
            let _ = took.send(());
            forget(&waiting, client);
        }
    }

    /// Nobody waits for it any more, and it must not run later.
    fn give_up(&self, number: u64) {
        let mut waiting = self.waiting();
        if let Some((client, _)) = waiting.requests.remove(&number) {
            forget(&waiting, client);
        }
    }
}

fn send(waiting: &Waiting, client: Uuid, request: Option<Request>) -> Result<(), String> {
    let sink = waiting.sink.as_ref().ok_or(UNREACHABLE)?;
    let payload = serde_json::to_vec(&Wanted { request }).map_err(|error| error.to_string())?;
    sink.publish_retained_to(
        client,
        clients_run_wanted_v1::STATE_KIND.as_str().to_owned(),
        payload,
    )
    .map_err(|error| error.to_string())
}

/// Keep nothing for `client`, unless it is asked for something else already.
fn forget(waiting: &Waiting, client: Uuid) {
    if waiting.requests.values().all(|(asked, _)| *asked != client) {
        // A client that is gone took it along.
        let _ = send(waiting, client, None);
    }
}

/// Gives a request up when its caller goes away.
struct Asked<'a>(&'a Runs, u64);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.0.give_up(self.1);
    }
}

/// The session `pane` runs in; none when this server has no such pane.
async fn session_of(cx: &Call, pane: Uuid) -> Result<Option<Uuid>, String> {
    let host = cx.host().ok_or(UNREACHABLE)?;
    let listed = pane_runtime_state::client::list_pane_processes(&mut host.clone())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("the panes are not known: {error:?}"))?;
    let mut panes = listed.panes.into_iter();
    Ok(panes
        .find(|process| process.pane_id == pane)
        .map(|process| process.session_id))
}

impl clients_run_v1::v1::ClientsRunV1 for ClientsPlugin {
    async fn run(
        &self,
        cx: &Call,
        client_id: Option<Uuid>,
        shown_pane_id: Option<Uuid>,
        plugin_id: String,
        command: String,
        arguments: Vec<String>,
    ) -> author::Result<Result<Uuid, String>> {
        let shown = match shown_pane_id {
            Some(pane) if client_id.is_none() => match session_of(cx, pane).await {
                Ok(session) => session,
                Err(error) => return Ok(Err(error)),
            },
            _ => None,
        };
        let events = self.events();
        let shown = shown.map(SessionId);
        let client = match target::resolve(
            &events,
            cx.caller_client_id(),
            client_id,
            shown,
            target::Several::LastUsed,
        ) {
            Ok(target) => target.client_id,
            Err(error) => return Ok(Err(error)),
        };
        let (number, taken) = match self.runs.ask(client, plugin_id, command, arguments) {
            Ok(asked) => asked,
            Err(error) => return Ok(Err(error)),
        };
        let _asked = Asked(&self.runs, number);
        Ok(match time::timeout(PATIENCE, taken).await {
            Ok(Ok(())) => Ok(client),
            _ => Err(NO_ANSWER.to_owned()),
        })
    }

    // The bodies are async by signature.
    #[allow(clippy::unused_async_trait_impl)]
    async fn taken(&self, _cx: &Call, number: u64) -> author::Result<()> {
        self.runs.taken(number);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use bmux_plugin_sdk::WireEventSinkError;

    use super::*;

    #[derive(Default)]
    struct Kept(StdMutex<BTreeMap<Uuid, Option<Request>>>);

    impl WireEventSink for Kept {
        fn publish(&self, _: bmux_ipc::Event) -> Result<(), WireEventSinkError> {
            panic!("everybody was asked");
        }

        fn publish_retained_to(
            &self,
            recipient: Uuid,
            _: String,
            payload: Vec<u8>,
        ) -> Result<(), WireEventSinkError> {
            let wanted: Wanted = serde_json::from_slice(&payload).unwrap();
            self.0.lock().unwrap().insert(recipient, wanted.request);
            Ok(())
        }
    }

    #[test]
    fn only_the_client_asked_hears_of_a_request_and_nothing_is_left_of_it() {
        let [asked, other] = [1, 2].map(Uuid::from_u128);
        let kept = Arc::new(Kept::default());
        let runs = Runs::default();
        assert_eq!(
            runs.ask(asked, String::new(), String::new(), Vec::new())
                .err()
                .as_deref(),
            Some(UNREACHABLE)
        );
        runs.reach(Some(kept.clone()));
        let ask = |argument: &str| {
            runs.ask(
                asked,
                "bmux.theme".to_owned(),
                "pick-theme".to_owned(),
                vec![argument.to_owned()],
            )
            .unwrap()
        };
        let what = || {
            let kept = kept.0.lock().unwrap();
            assert!(!kept.contains_key(&other));
            kept[&asked].as_ref().map(|one| one.arguments[0].clone())
        };
        let (first, mut taken) = ask("effects");
        assert_eq!(what().as_deref(), Some("effects"));
        assert!(taken.try_recv().is_err());
        runs.taken(first);
        assert!(taken.try_recv().is_ok());
        assert_eq!(what(), None);

        // One that is given up leaves the next alone.
        let (old, _taken) = ask("themes");
        let (new, _taken) = ask("borders");
        assert!(new > old);
        drop(Asked(&runs, old));
        assert_eq!(what().as_deref(), Some("borders"));
        drop(Asked(&runs, new));
        assert_eq!(what(), None);
    }
}
