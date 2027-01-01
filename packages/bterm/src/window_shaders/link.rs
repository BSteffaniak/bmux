//! The window's shaders and the attachment: what the plugins say, and telling them what is
//! drawn. The attachment has its own thread; everything passes through here.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bmux_appearance::{RUNTIME_APPEARANCE_STATE_KIND, RuntimeAppearance};
use bmux_cli::attach::{AsyncServiceClient, EventBus};
use bmux_ipc::ErrorCode;
use bmux_plugin_sdk::{EventPayload, TypedDispatchClientError, TypedServiceClientError};
use bmux_render_shaders::Catalog;
use bmux_shaders_plugin_api::{
    shaders_answers_v1, shaders_chosen_v1, shaders_late_types, shaders_late_v1, shaders_looks_v1,
    shaders_orders_v1, shaders_samples_v1, shaders_theme_v1, shaders_types, shaders_wanted_v1,
    shaders_window_v1,
};

/// A report that could not be sent is sent again after these times, then with the next change:
/// a server without the plugin is not asked for ever.
const AGAIN: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
];

/// A server that has not said by then what the theme and the user want has nobody to say it.
const SILENT: Duration = Duration::from_secs(5);

/// What plugins said since the window looked.
#[derive(Default)]
pub struct News {
    /// Commands to carry out, and the count they belong to.
    pub orders: Option<shaders_types::Orders>,
    /// What to do with looks whose frames come late.
    pub answers: Option<shaders_late_types::Answers>,
    pub theme: Option<shaders_theme_v1::ThemeShaders>,
    pub choice: Option<shaders_chosen_v1::Choice>,
    pub appearance: Option<RuntimeAppearance>,
    pub samples: Option<Vec<shaders_samples_v1::Sample>>,
}

/// What the window says of its shaders.
#[derive(Clone, Default)]
pub struct Told {
    /// That of the last orders.
    pub epoch: u64,
    pub report: shaders_types::Report,
    /// That of the last answers.
    pub answers_epoch: u64,
    pub late: shaders_late_types::Late,
}

#[derive(Default)]
struct State {
    news: News,
    /// The newest report, until it is sent.
    report: Option<Told>,
    /// The last one that was, for a server that knows nothing yet.
    sent: Option<Told>,
    /// The server is from before windows asked about late looks. Nobody is asked then.
    cannot_ask: bool,
    services: Option<AsyncServiceClient>,
    /// Whether the server said what the theme and the user want: until then, the window draws
    /// what the last one was asked for.
    told: (bool, bool),
    /// Where this window's shaders are, for whoever wants to know them all.
    catalog: Catalog,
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
        let news = &state.news;
        news.orders.is_some()
            || news.answers.is_some()
            || news.theme.is_some()
            || news.choice.is_some()
            || news.appearance.is_some()
            || news.samples.is_some()
    }

    pub fn set_catalog(&self, catalog: Catalog) {
        self.state().catalog = catalog;
    }

    /// Reads every shader and tells the plugin.
    async fn offer_looks(&self) {
        let catalog = self.state().catalog.clone();
        let read = bmux_plugin_sdk::rt::spawn_blocking(move || super::looks::all(&catalog));
        let Ok(looks) = read.await else { return };
        let Some(mut services) = self.state().services.clone() else {
            return;
        };
        // Whoever asked was told that nobody answered.
        if let Err(error) = shaders_looks_v1::client::offer(&mut services, looks).await {
            eprintln!("bterm: the window's shaders could not be told: {error}");
        }
    }

    /// Tells the plugin what the window draws. Only the newest report is sent, except that
    /// failures in one that never went out are not lost.
    pub fn report(&self, mut told: Told) {
        let mut state = self.state();
        if let Some(old) = state.report.take()
            && old.epoch == told.epoch
        {
            let mut failed = old.report.failed;
            failed.append(&mut told.report.failed);
            told.report.failed = failed;
        }
        state.report = Some(told);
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
    pub fn connected(&self, services: AsyncServiceClient, wake: impl Fn() + Send + Sync + 'static) {
        let mut state = self.state();
        let first = state.services.replace(services).is_none();
        // It may be a newer server.
        state.cannot_ask = false;
        drop(state);
        if !first {
            self.repeat();
        } else if bmux_plugin_sdk::rt::runtime_available() {
            let link = self.clone();
            let _task = bmux_plugin_sdk::rt::spawn_named("bterm-shader-reports", async move {
                switchy_async::select! {
                    () = link.send_reports(&wake) => {}
                    () = async {
                        switchy_async::time::sleep(SILENT).await;
                        if link.nothing_more() {
                            wake();
                        }
                        std::future::pending::<()>().await;
                    } => {}
                }
            });
        }
    }

    /// Whoever did not say what to draw wants nothing. Returns whether that is news.
    fn nothing_more(&self) -> bool {
        let mut state = self.state();
        let (theme, choice) = std::mem::replace(&mut state.told, (true, true));
        if !theme {
            state.news.theme.get_or_insert_default();
        }
        if !choice {
            state.news.choice.get_or_insert_default();
        }
        drop(state);
        !theme || !choice
    }

    fn next_report(&self) -> Option<(Told, AsyncServiceClient)> {
        let mut state = self.state();
        let services = state.services.clone()?;
        Some((state.report.take()?, services))
    }

    /// The plugin has what was `told` and gave `orders` for it. Returns whether they say
    /// anything.
    fn answered(&self, mut told: Told, orders: shaders_types::Orders) -> bool {
        let mut state = self.state();
        // Sent again, its failures would be told twice.
        told.report.failed.clear();
        let news = orders.epoch != told.epoch || !orders.commands.is_empty();
        state.sent = Some(told);
        if news {
            state.news.orders = Some(orders);
        }
        drop(state);
        news
    }

    /// Tells the plugin of late looks, where it knows of such. Returns whether it said anything
    /// new.
    async fn tell_late(
        &self,
        services: &mut AsyncServiceClient,
        told: &Told,
    ) -> Result<bool, TypedServiceClientError> {
        if self.state().cannot_ask {
            return Ok(false);
        }
        let epoch = told.answers_epoch;
        match shaders_late_v1::client::report(services, epoch, told.late.clone()).await {
            Ok(answers) => {
                let news = answers.epoch != epoch || !answers.given.is_empty();
                if news {
                    self.state().news.answers = Some(answers);
                }
                Ok(news)
            }
            Err(error) if is_missing(&error) => {
                self.state().cannot_ask = true;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Tells the plugin everything. Returns whether it said anything new.
    async fn send(
        &self,
        services: &mut AsyncServiceClient,
        told: &Told,
    ) -> Result<bool, TypedServiceClientError> {
        // First, as the report wakes who watches both.
        let answers = self.tell_late(services, told).await?;
        let report = told.report.clone();
        let orders = shaders_window_v1::client::report(services, told.epoch, report).await?;
        Ok(self.answered(told.clone(), orders) || answers)
    }

    async fn send_reports(&self, wake: &(impl Fn() + Sync)) {
        let mut failures = 0;
        loop {
            let next = self.next_report();
            let Some((told, mut services)) = next else {
                self.0.more.notified().await;
                failures = 0;
                continue;
            };
            if let Ok(news) = self.send(&mut services, &told).await {
                failures = 0;
                if news {
                    wake();
                }
                continue;
            }
            self.state().report.get_or_insert(told);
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
            |state, orders| state.news.orders = Some(orders),
            wake.clone(),
        );
        self.keep(
            events,
            &shaders_answers_v1::STATE_KIND,
            shaders_late_types::Answers::default(),
            |state, answers| state.news.answers = Some(answers),
            wake.clone(),
        );
        self.keep(
            events,
            &shaders_theme_v1::STATE_KIND,
            shaders_theme_v1::ThemeShaders::default(),
            |state, theme| {
                state.news.theme = Some(theme);
                state.told.0 = true;
            },
            wake.clone(),
        );
        self.keep(
            events,
            &shaders_chosen_v1::STATE_KIND,
            shaders_chosen_v1::Choice::default(),
            |state, choice| {
                state.news.choice = Some(choice);
                state.told.1 = true;
            },
            wake.clone(),
        );
        self.keep(
            events,
            &shaders_samples_v1::STATE_KIND,
            shaders_samples_v1::Samples::default(),
            |state, samples| state.news.samples = Some(samples.samples),
            wake.clone(),
        );
        self.answer_wishes(events);
        self.keep(
            events,
            &RUNTIME_APPEARANCE_STATE_KIND,
            RuntimeAppearance::default(),
            |state, appearance| state.news.appearance = Some(appearance),
            wake,
        );
    }

    /// Says which looks there are whenever that is wanted.
    fn answer_wishes(&self, events: &EventBus) {
        let Some(mut wanted) = feed(
            events,
            &shaders_wanted_v1::STATE_KIND,
            &shaders_wanted_v1::Wanted::default(),
        ) else {
            return;
        };
        let link = self.clone();
        let _task = bmux_plugin_sdk::rt::spawn_named("bterm-shader-looks", async move {
            loop {
                let wish = wanted.borrow_and_update().looks;
                if wish > 0 {
                    link.offer_looks().await;
                }
                if wanted.changed().await.is_err() {
                    return;
                }
            }
        });
    }

    /// Puts every value of one kept state into the news. `nothing` stands until there is one.
    fn keep<T>(
        &self,
        events: &EventBus,
        kind: &bmux_plugin_sdk::PluginEventKind,
        nothing: T,
        put: fn(&mut State, T),
        wake: impl Fn() + Send + 'static,
    ) where
        T: EventPayload + Clone + PartialEq + Send + Sync + 'static,
    {
        let Some(mut feed) = feed(events, kind, &nothing) else {
            return;
        };
        let link = self.clone();
        let _task = bmux_plugin_sdk::rt::spawn_named("bterm-shader-state", async move {
            let mut last = nothing;
            // The first thing said is news also when it is that there is nothing.
            let (mut said, mut heard) = (false, false);
            loop {
                let now = T::clone(&feed.borrow_and_update());
                if now != last || std::mem::take(&mut said) {
                    put(&mut link.state(), now.clone());
                    last = now;
                    wake();
                }
                if feed.changed().await.is_err() {
                    return;
                }
                said = !std::mem::replace(&mut heard, true);
            }
        });
    }
}

/// What plugins keep of one kind; `nothing` until there is any.
fn feed<T>(
    events: &EventBus,
    kind: &bmux_plugin_sdk::PluginEventKind,
    nothing: &T,
) -> Option<switchy_async::sync::watch::Receiver<Arc<T>>>
where
    T: EventPayload + Clone + Send + Sync + 'static,
{
    if let Ok((_, feed)) = events.subscribe_state::<T>(kind) {
        return Some(feed);
    }
    // Not forwarded yet: hold the channel so the forwarded state lands in it.
    events.register_state_channel(kind.clone(), nothing.clone());
    let (_, feed) = events.subscribe_state::<T>(kind).ok()?;
    Some(feed)
}

/// Whether the server has no such service. One that checks contracts says so by its code alone.
fn is_missing(error: &TypedServiceClientError) -> bool {
    error.is_service_absent()
        || matches!(
            error,
            TypedServiceClientError::Dispatch(TypedDispatchClientError::Server {
                code: ErrorCode::ServiceIncompatible,
                ..
            })
        )
}

#[cfg(test)]
mod tests {
    use bmux_shaders_plugin_api::shaders_late_types::{Answers, Given, Late, SlowAnswer};
    use bmux_shaders_plugin_api::shaders_types::{Numbered, Orders, ShaderCommand};

    use super::*;

    /// Tells a server twice what the window draws. Returns what it was asked, and the news.
    async fn told(refuses_late: Option<(ErrorCode, &'static str)>) -> (Vec<String>, News) {
        let (sender, mut requests) = switchy_async::sync::mpsc::channel(4);
        let mut services = AsyncServiceClient::bind(1, sender).unwrap();
        let server = switchy_async::task::spawn(async move {
            let mut asked = Vec::new();
            while let Some(request) = requests.recv().await {
                asked.push(request.interface_id.clone());
                if request.interface_id == shaders_window_v1::INTERFACE_ID.as_str() {
                    let orders = Orders {
                        epoch: 7,
                        commands: vec![Numbered {
                            sequence: 1,
                            command: ShaderCommand::NextPreset,
                        }],
                    };
                    let _ = request
                        .respond(Ok(bmux_plugin_sdk::encode_service_message(&orders).unwrap()));
                } else if let Some((code, message)) = refuses_late {
                    let _ = request.refuse(code, message.into());
                } else {
                    let answers = Answers {
                        epoch: 7,
                        given: vec![Given {
                            sequence: 2,
                            shader: "crt@window".into(),
                            target: None,
                            answer: SlowAnswer::Keep,
                        }],
                    };
                    let _ = request.respond(Ok(
                        bmux_plugin_sdk::encode_service_message(&answers).unwrap()
                    ));
                }
            }
            asked
        });
        let link = Link::default();
        let told = Told {
            late: Late {
                done: 1,
                ..Late::default()
            },
            ..Told::default()
        };
        for _ in 0..2 {
            assert!(link.send(&mut services, &told).await.unwrap());
        }
        drop(services);
        (server.await.unwrap(), link.news())
    }

    /// A server from before windows asked about late looks changes the shaders as ever.
    #[switchy_async::test]
    async fn a_server_that_knows_no_questions_is_told_the_rest() {
        for refusal in [
            (ErrorCode::NotFound, "no provider for service"),
            (
                ErrorCode::ServiceIncompatible,
                "no checked BPDL provider registered for service route",
            ),
        ] {
            let (asked, news) = told(Some(refusal)).await;
            assert_eq!(news.orders.unwrap().commands.len(), 1);
            assert_eq!(news.answers, None);
            assert_eq!(asked.len(), 3, "it is asked once: {asked:?}");
        }
    }

    #[switchy_async::test]
    async fn a_server_that_knows_questions_gives_the_answers() {
        let (asked, news) = told(None).await;
        assert_eq!(asked.len(), 4, "{asked:?}");
        assert_eq!(news.answers.unwrap().given[0].answer, SlowAnswer::Keep);
        assert!(news.orders.is_some());
    }
}
