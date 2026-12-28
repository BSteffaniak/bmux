//! The service: windows report here, and everybody else changes them through here.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bmux_plugin_sdk::WireEventSink;
use bmux_plugin_sdk::author::{self, Call};
use bmux_shaders_plugin_api::shaders_orders_v1;
use bmux_shaders_plugin_api::shaders_types::{Orders, Report, ShaderCommand, Window};
use switchy_async::sync::watch;
use switchy_uuid::Uuid;

use crate::ShadersPlugin;
use crate::declaration::provides::{shaders_control_v1, shaders_state_v1, shaders_window_v1};
use crate::notices::Notices;
use crate::registry::{Registry, Ticket};

/// A window carries a command out with its next frame, or it is stuck.
const PATIENCE: Duration = Duration::from_secs(5);

pub struct Server {
    registry: Mutex<Registry>,
    sink: Option<Arc<dyn WireEventSink>>,
    /// Counts reports, to wait for one.
    reports: watch::Sender<u64>,
    notices: Notices,
}

impl Server {
    pub fn new(epoch: u64, sink: Option<Arc<dyn WireEventSink>>, notices: Notices) -> Self {
        Self {
            registry: Mutex::new(Registry::new(epoch)),
            sink,
            reports: watch::channel(0).0,
            notices,
        }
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
            let _ = sink.clear_retained_to(client, shaders_orders_v1::STATE_KIND.as_str());
        }
    }

    pub fn report(&self, client: Uuid, epoch: u64, report: Report) -> Orders {
        let mut registry = self.registry();
        let problems = registry.new_problems(client, &report);
        let orders = registry.report(client, epoch, report);
        drop(registry);
        self.notices.show(problems);
        self.reports
            .send_modify(|count| *count = count.wrapping_add(1));
        orders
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
