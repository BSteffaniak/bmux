//! The service: windows report here, and everybody else changes them through here.

use std::time::Duration;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use bmux_plugin_sdk::WireEventSink;
use bmux_plugin_sdk::author::{self, Call};
use bmux_shaders_plugin_api::shaders_answers_v1;
use bmux_shaders_plugin_api::shaders_late_types::{Answers, Late, SlowAnswer, WindowLate};
use bmux_shaders_plugin_api::shaders_orders_v1;
use bmux_shaders_plugin_api::shaders_types::{Orders, Report, ShaderCommand, Window};
use bmux_shaders_plugin_api::shaders_wanted_v1::{self, Wanted};
use bmux_shaders_plugin_api::shaders_watch_v1::Look;
use switchy_async::sync::watch;
use switchy_uuid::Uuid;

use crate::ShadersPlugin;
use crate::declaration::provides::{
    shaders_control_v1, shaders_late_state_v1, shaders_late_v1, shaders_looks_v1, shaders_state_v1,
    shaders_watch_v1, shaders_window_v1,
};
use crate::notices::Notices;
use crate::questions::Questions;
use crate::registry::{Registry, Ticket};

/// A window carries a command out with its next frame, or it is stuck.
const PATIENCE: Duration = Duration::from_secs(5);

/// How long a panel waits for news before it asks again: well within the 5 seconds that a client
/// gives any call unless `general.server_timeout` says otherwise.
const NEWS: Duration = Duration::from_secs(3);

pub struct Server {
    registry: Mutex<Registry>,
    sink: Option<Arc<dyn WireEventSink>>,
    /// Counts reports, to wait for one.
    reports: watch::Sender<u64>,
    notices: Notices,
    questions: OnceLock<Questions>,
}

impl Server {
    pub fn new(epoch: u64, sink: Option<Arc<dyn WireEventSink>>, notices: Notices) -> Self {
        Self {
            registry: Mutex::new(Registry::new(epoch)),
            sink,
            reports: watch::channel(0).0,
            notices,
            questions: OnceLock::new(),
        }
    }

    pub fn ask_with(&self, questions: Questions) {
        let _ = self.questions.set(questions);
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets windows that were closed. Nothing says when one is, so this looks before each
    /// answer.
    fn retire(&self) {
        let Some(sink) = &self.sink else { return };
        let gone = self
            .registry()
            .retire(|client| sink.is_connected(client) == Some(false));
        for client in gone {
            // What was kept for it goes with its connection too.
            for kind in [
                shaders_orders_v1::STATE_KIND,
                shaders_wanted_v1::STATE_KIND,
                shaders_answers_v1::STATE_KIND,
            ] {
                let _ = sink.clear_retained_to(client, kind.as_str());
            }
        }
    }

    pub fn report(&self, client: Uuid, epoch: u64, report: Report) -> Orders {
        let mut registry = self.registry();
        let problems = registry.new_problems(client, &report);
        let orders = registry.report(client, epoch, report);
        drop(registry);
        self.notices.show(problems);
        self.heard();
        orders
    }

    /// What a window says of its late looks. Its report follows, and wakes who watches it.
    fn report_late(&self, client: Uuid, epoch: u64, late: Late) -> Answers {
        let mut registry = self.registry();
        let question = registry
            .asks_anew(client, &late)
            .then(|| late.question.clone());
        let answers = registry.report_late(client, epoch, late);
        drop(registry);
        if let (Some(question), Some(questions)) = (question, self.questions.get()) {
            questions.show(client, question);
        }
        answers
    }

    pub fn answer(
        &self,
        client: Option<Uuid>,
        shader: &str,
        target: Option<&str>,
        answer: SlowAnswer,
    ) -> Result<(), String> {
        self.retire();
        let sink = self
            .sink
            .as_ref()
            .ok_or("this bmux cannot reach its windows")?;
        // Sent under the lock: the last answers kept for a window must be the newest.
        let mut registry = self.registry();
        for (client, answers) in registry.answer(client, shader, target, answer)? {
            let payload = serde_json::to_vec(&answers).map_err(|error| error.to_string())?;
            let kind = shaders_answers_v1::STATE_KIND.as_str().to_owned();
            sink.publish_retained_to(client, kind, payload)
                .map_err(|error| error.to_string())?;
        }
        drop(registry);
        Ok(())
    }

    /// A window said something.
    fn heard(&self) {
        self.reports
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// What `client` draws, as soon as that is not revision `seen`.
    async fn watch(&self, client: Uuid, seen: Option<u64>) -> Option<Report> {
        let mut reports = self.reports.subscribe();
        let known = || {
            self.registry()
                .report_of(client)
                .map(|report| report.revision)
        };
        let _ = bmux_plugin_sdk::rt::time::timeout(NEWS, async {
            loop {
                reports.borrow_and_update();
                if seen.is_none() || known() != seen || reports.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        self.registry().report_of(client).cloned()
    }

    /// Ask a window for its looks. None when no such window is known.
    fn ask_for_looks(&self, client: Uuid) -> Result<Option<u64>, String> {
        let sink = self
            .sink
            .as_ref()
            .ok_or("this bmux cannot reach its windows")?;
        // Sent under the lock: the last question kept for a window must be the newest.
        let mut registry = self.registry();
        let Some(asked) = registry.ask_for_looks(client) else {
            return Ok(None);
        };
        let wanted =
            serde_json::to_vec(&Wanted { looks: asked }).map_err(|error| error.to_string())?;
        let kind = shaders_wanted_v1::STATE_KIND.as_str().to_owned();
        let sent = sink.publish_retained_to(client, kind, wanted);
        drop(registry);
        sent.map_err(|error| error.to_string())?;
        Ok(Some(asked))
    }

    async fn looks(&self, client: Uuid) -> Result<Vec<Look>, String> {
        let mut reports = self.reports.subscribe();
        let Some(asked) = self.ask_for_looks(client)? else {
            return Ok(Vec::new());
        };
        bmux_plugin_sdk::rt::time::timeout(PATIENCE, async {
            loop {
                reports.borrow_and_update();
                let looks = self.registry().looks(client, asked);
                if let Some(looks) = looks {
                    return Ok(looks);
                }
                if reports.changed().await.is_err() {
                    return Err("the shaders plugin stopped".to_owned());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err("the window did not say which shaders it has".to_owned()))
    }

    fn offer(&self, client: Uuid, looks: Vec<Look>) {
        self.registry().offer(client, looks);
        self.heard();
    }

    pub fn windows(&self) -> Vec<Window> {
        self.retire();
        self.registry().windows()
    }

    pub fn send(
        &self,
        client: Option<Uuid>,
        command: &ShaderCommand,
    ) -> Result<Vec<Ticket>, String> {
        self.retire();
        let sink = self
            .sink
            .as_ref()
            .ok_or("this bmux cannot reach its windows")?;
        // Sent under the lock: the last orders kept for a window must be the newest.
        let mut registry = self.registry();
        let mut tickets = Vec::new();
        for (ticket, orders) in registry.order(client, command)? {
            let payload = serde_json::to_vec(&orders).map_err(|error| error.to_string())?;
            sink.publish_retained_to(
                ticket.client,
                shaders_orders_v1::STATE_KIND.as_str().to_owned(),
                payload,
            )
            .map_err(|error| error.to_string())?;
            tickets.push(ticket);
        }
        drop(registry);
        Ok(tickets)
    }

    pub async fn run(
        &self,
        client: Option<Uuid>,
        command: &ShaderCommand,
    ) -> Result<Vec<Window>, String> {
        let mut reports = self.reports.subscribe();
        let mut waiting = self.send(client, command)?;
        let mut failures: Vec<String> = Vec::new();
        let answered = bmux_plugin_sdk::rt::time::timeout(PATIENCE, async {
            loop {
                reports.borrow_and_update();
                waiting.retain(|ticket| {
                    let outcome = self.registry().outcome(*ticket);
                    let open = outcome.is_none();
                    failures.extend(outcome.and_then(Result::err));
                    open
                });
                if waiting.is_empty() || reports.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        if answered.is_err() {
            self.retire();
            failures.push("a window did not answer".to_owned());
        }
        if failures.is_empty() {
            Ok(self.windows())
        } else {
            failures.dedup();
            Err(failures.join("; "))
        }
    }
}

impl shaders_window_v1::v1::ShadersWindowV1 for ShadersPlugin {
    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn report(&self, cx: &Call, epoch: u64, report: Report) -> author::Result<Orders> {
        // Never a client named in the message: a window speaks for itself.
        let client = cx
            .caller_client_id()
            .ok_or_else(|| author::Error::failed("only an attached window reports"))?;
        Ok(self.server()?.report(client, epoch, report))
    }
}

fn caller(cx: &Call) -> author::Result<Uuid> {
    cx.caller_client_id()
        .ok_or_else(|| author::Error::failed("only an attached window has shaders"))
}

impl shaders_looks_v1::v1::ShadersLooksV1 for ShadersPlugin {
    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn offer(&self, cx: &Call, looks: Vec<Look>) -> author::Result<()> {
        self.server()?.offer(caller(cx)?, looks);
        Ok(())
    }
}

impl shaders_watch_v1::v1::ShadersWatchV1 for ShadersPlugin {
    async fn watch(&self, cx: &Call, seen: Option<u64>) -> author::Result<Option<Report>> {
        Ok(self.server()?.watch(caller(cx)?, seen).await)
    }

    async fn looks(&self, cx: &Call) -> author::Result<Vec<Look>> {
        self.server()?
            .looks(caller(cx)?)
            .await
            .map_err(author::Error::failed)
    }
}

impl shaders_late_v1::v1::ShadersLateV1 for ShadersPlugin {
    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn report(&self, cx: &Call, epoch: u64, late: Late) -> author::Result<Answers> {
        Ok(self.server()?.report_late(caller(cx)?, epoch, late))
    }

    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn answer(
        &self,
        _cx: &Call,
        client: Option<Uuid>,
        shader: String,
        target: Option<String>,
        answer: SlowAnswer,
    ) -> author::Result<Result<(), String>> {
        Ok(self
            .server()?
            .answer(client, &shader, target.as_deref(), answer))
    }
}

impl shaders_late_state_v1::v1::ShadersLateStateV1 for ShadersPlugin {
    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn mine(&self, cx: &Call) -> author::Result<Option<Late>> {
        let client = caller(cx)?;
        Ok(self.server()?.registry().late_of(client).cloned())
    }

    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn windows(&self, _cx: &Call) -> author::Result<Vec<WindowLate>> {
        let server = self.server()?;
        server.retire();
        Ok(server.registry().late())
    }
}

impl shaders_state_v1::v1::ShadersStateV1 for ShadersPlugin {
    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn windows(&self, _cx: &Call) -> author::Result<Vec<Window>> {
        Ok(self.server()?.windows())
    }
}

impl shaders_control_v1::v1::ShadersControlV1 for ShadersPlugin {
    async fn run(
        &self,
        _cx: &Call,
        client: Option<Uuid>,
        command: ShaderCommand,
    ) -> author::Result<Result<Vec<Window>, String>> {
        Ok(self.server()?.run(client, &command).await)
    }

    // Provider methods are `async fn` by signature; this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn send(
        &self,
        _cx: &Call,
        client: Option<Uuid>,
        command: ShaderCommand,
    ) -> author::Result<Result<(), String>> {
        Ok(self.server()?.send(client, &command).map(|_| ()))
    }
}
