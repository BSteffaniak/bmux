//! The window's shaders and the attachment: what the plugins say, and telling them what is
//! drawn. The attachment has its own thread; everything passes through here.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bmux_appearance::{RUNTIME_APPEARANCE_STATE_KIND, RuntimeAppearance};
use bmux_cli::attach::{AsyncServiceClient, EventBus};
use bmux_plugin_sdk::EventPayload;
use bmux_shaders_plugin_api::{
    shaders_orders_v1, shaders_theme_v1, shaders_types, shaders_window_v1,
};

/// A report that could not be sent is sent again after these times, then with the next change:
/// a server without the plugin is not asked for ever.
const AGAIN: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
];

/// What plugins said since the window looked.
#[derive(Default)]
pub struct News {
    /// Commands to carry out, and the count they belong to.
    pub orders: Option<shaders_types::Orders>,
    pub theme: Option<shaders_theme_v1::ThemeShaders>,
    pub appearance: Option<RuntimeAppearance>,
}

#[derive(Default)]
struct State {
    news: News,
    /// The epoch of the last orders and the newest report, until it is sent.
    report: Option<(u64, shaders_types::Report)>,
    /// The last one that was, for a server that knows nothing yet.
    sent: Option<(u64, shaders_types::Report)>,
    services: Option<AsyncServiceClient>,
}

/// Shared by the window and its attachment.
#[derive(Clone, Default)]
pub struct Link(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// There is something to send.
    more: switchy_async::sync::Notify,
}

impl Link {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is new since the last call.
    pub fn news(&self) -> News {
        std::mem::take(&mut self.state().news)
    }

    pub fn has_news(&self) -> bool {
        let state = self.state();
        state.news.orders.is_some() || state.news.theme.is_some() || state.news.appearance.is_some()
    }

    /// Tells the plugin what the window draws. Only the newest report is sent, except that
    /// failures in one that never went out are not lost.
    pub fn report(&self, epoch: u64, mut report: shaders_types::Report) {
        let mut state = self.state();
        if let Some((unsent, old)) = state.report.take()
            && unsent == epoch
        {
            let mut failed = old.failed;
            failed.append(&mut report.failed);
            report.failed = failed;
        }
        state.report = Some((epoch, report));
        drop(state);
        self.0.more.notify_one();
    }

    /// Says again what the window draws: the plugin may have started anew.
    pub fn repeat(&self) {
        let mut state = self.state();
        if state.report.is_none() {
            state.report = state.sent.clone();
        }
        let any = state.report.is_some();
        drop(state);
        if any {
            self.0.more.notify_one();
        }
    }

    /// The attachment's plugins can be called through `services`. Called on the attachment's
    /// runtime, again after each reconnection.
    pub fn connected(&self, services: AsyncServiceClient, wake: impl Fn() + Send + 'static) {
        let first = self.state().services.replace(services).is_none();
        if !first {
            self.repeat();
        } else if bmux_plugin_sdk::rt::runtime_available() {
            let link = self.clone();
            let _task = bmux_plugin_sdk::rt::spawn_named("bterm-shader-reports", async move {
                link.send_reports(wake).await;
            });
        }
    }

    fn next_report(&self) -> Option<((u64, shaders_types::Report), AsyncServiceClient)> {
        let mut state = self.state();
        let services = state.services.clone()?;
        Some((state.report.take()?, services))
    }

    /// The plugin has `report` and gave `orders` for it. Returns whether they say anything.
    fn answered(
        &self,
        epoch: u64,
        report: shaders_types::Report,
        orders: shaders_types::Orders,
    ) -> bool {
        let mut state = self.state();
        // Sent again, its failures would be told twice.
        let failed = Vec::new();
        state.sent = Some((epoch, shaders_types::Report { failed, ..report }));
        let news = orders.epoch != epoch || !orders.commands.is_empty();
        if news {
            state.news.orders = Some(orders);
        }
        drop(state);
        news
    }

    async fn send_reports(self, wake: impl Fn()) {
        let mut failures = 0;
        loop {
            let next = self.next_report();
            let Some(((epoch, report), mut services)) = next else {
                self.0.more.notified().await;
                failures = 0;
                continue;
            };
            let answer =
                shaders_window_v1::client::report(&mut services, epoch, report.clone()).await;
            if let Ok(orders) = answer {
                failures = 0;
                if self.answered(epoch, report, orders) {
                    wake();
                }
                continue;
            }
            self.state().report.get_or_insert((epoch, report));
            let more = self.0.more.notified();
            if let Some(pause) = AGAIN.get(failures) {
                failures += 1;
                switchy_async::select! {
                    () = switchy_async::time::sleep(*pause) => {}
                    () = more => {}
                }
            } else {
                more.await;
            }
        }
    }

    /// Follows what plugins keep for this client on `events`, calling `wake` for news. Runs
    /// on the attachment's runtime until the attachment ends.
    pub fn follow(&self, events: &EventBus, wake: impl Fn() + Clone + Send + 'static) {
        if !bmux_plugin_sdk::rt::runtime_available() {
            return;
        }
        self.keep(
            events,
            &shaders_orders_v1::STATE_KIND,
            shaders_types::Orders::default(),
            |news, orders| news.orders = Some(orders),
            wake.clone(),
        );
        self.keep(
            events,
            &shaders_theme_v1::STATE_KIND,
            shaders_theme_v1::ThemeShaders::default(),
            |news, theme| news.theme = Some(theme),
            wake.clone(),
        );
        self.keep(
            events,
            &RUNTIME_APPEARANCE_STATE_KIND,
            RuntimeAppearance::default(),
            |news, appearance| news.appearance = Some(appearance),
            wake,
        );
    }

    /// Puts every value of one kept state into the news. `nothing` stands until there is one.
    fn keep<T>(
        &self,
        events: &EventBus,
        kind: &bmux_plugin_sdk::PluginEventKind,
        nothing: T,
        put: fn(&mut News, T),
        wake: impl Fn() + Send + 'static,
    ) where
        T: EventPayload + Clone + PartialEq + Send + Sync + 'static,
    {
        let mut feed = match events.subscribe_state::<T>(kind) {
            Ok((_, feed)) => feed,
            Err(_) => {
                // Not forwarded yet: hold the channel so the forwarded state lands in it.
                events.register_state_channel(kind.clone(), nothing.clone());
                match events.subscribe_state::<T>(kind) {
                    Ok((_, feed)) => feed,
                    Err(_) => return,
                }
            }
        };
        let link = self.clone();
        let _task = bmux_plugin_sdk::rt::spawn_named("bterm-shader-state", async move {
            let mut last = nothing;
            loop {
                let now = T::clone(&feed.borrow_and_update());
                if now != last {
                    put(&mut link.state().news, now.clone());
                    last = now;
                    wake();
                }
                if feed.changed().await.is_err() {
                    return;
                }
            }
        });
    }
}
