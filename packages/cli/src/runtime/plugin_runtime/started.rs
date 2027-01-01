//! When a starting host tells its plugins that it started.
//!
//! It does so in the last of its startup steps, so that everything they
//! brought back (from saved state, for example) is there, and no client was
//! served yet. A step that hangs keeps the plugins waiting for a while only;
//! they are told then, and once more when the steps are done after all.
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bmux_plugin_runtime::startup::{StartupRegistry, StartupStep};
use switchy_async::sync::watch;
use switchy_thread::sync::Arc;

/// How long the startup steps may keep the plugins from hearing of the start.
const STEPS_LIMIT: Duration = Duration::from_secs(60);

/// How far a starting host is. Clones are of the same start.
#[derive(Clone)]
pub(in crate::runtime) struct Start(Arc<Progress>);

struct Progress {
    steps_done: watch::Sender<bool>,
    told: watch::Sender<Option<Told>>,
}

/// What the plugins found when they were told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) enum Told {
    Everything,
    /// The steps still ran, or did not end.
    Early,
}

impl Start {
    /// Follow the steps that `registry` has now, which are all.
    ///
    /// # Errors
    /// They run already.
    pub fn after_steps(registry: &StartupRegistry) -> Result<Self, String> {
        let start = Self(Arc::new(Progress {
            steps_done: watch::channel(false).0,
            told: watch::channel(None).0,
        }));
        registry.register(Arc::new(TellPlugins(start.clone())))?;
        Ok(start)
    }

    /// Wait until the plugins may be told, and say what they will find.
    pub async fn time_to_tell(&self) -> Told {
        match switchy_async::time::timeout(STEPS_LIMIT, self.steps_done()).await {
            Ok(()) => Told::Everything,
            Err(_) => Told::Early,
        }
    }

    /// The plugins were told, so that the host goes on.
    pub fn told(&self, told: Told) {
        self.0.told.send_replace(Some(told));
    }

    /// Wait until the plugins were told.
    pub async fn until_told(&self) -> Told {
        let mut told = self.0.told.subscribe();
        loop {
            let now = *told.borrow_and_update();
            if let Some(told) = now {
                return told;
            }
            // The sender is part of `self`.
            let _ = told.changed().await;
        }
    }

    /// Wait until every other step ended.
    pub async fn steps_done(&self) {
        let mut done = self.0.steps_done.subscribe();
        while !*done.borrow_and_update() {
            let _ = done.changed().await;
        }
    }
}

/// The step after all others.
struct TellPlugins(Start);

impl StartupStep for TellPlugins {
    fn id(&self) -> &'static str {
        "bmux.core/server_started"
    }

    fn run(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
        let start = self.0.clone();
        Box::pin(async move {
            start.0.steps_done.send_replace(true);
            start.until_told().await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Restore(Option<Duration>, Result<(), String>);

    impl StartupStep for Restore {
        fn id(&self) -> &'static str {
            "restore"
        }

        fn run(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
            let (takes, result) = (self.0, self.1.clone());
            Box::pin(async move {
                match takes {
                    Some(takes) => switchy_async::time::sleep(takes).await,
                    None => std::future::pending().await,
                }
                result
            })
        }
    }

    /// A start whose one step takes this long and ends so.
    fn start(takes: Option<Duration>, result: Result<(), String>) -> (Start, StartupRegistry) {
        let registry = StartupRegistry::default();
        registry
            .register(Arc::new(Restore(takes, result)))
            .expect("a step");
        let start = Start::after_steps(&registry).expect("a start");
        (start, registry)
    }

    #[switchy_async::test(start_paused = true)]
    async fn plugins_are_told_after_the_steps_and_before_the_host_goes_on() {
        for result in [Ok(()), Err("damaged".to_owned())] {
            let (start, registry) = start(Some(Duration::from_secs(9)), result);
            let mut run = Box::pin(registry.run());
            let mut telling = Box::pin(start.time_to_tell());
            switchy_async::select! {
                _ = &mut run => panic!("the host went on before the plugins were told"),
                told = &mut telling => assert_eq!(told, Told::Everything),
            }
            start.told(Told::Everything);
            let _ = run.await;
        }
    }

    #[switchy_async::test(start_paused = true)]
    async fn a_step_that_hangs_does_not_keep_the_news_forever() {
        let (start, registry) = start(None, Ok(()));
        let told = switchy_async::select! {
            _ = registry.run() => panic!("the step ended"),
            told = start.time_to_tell() => told,
        };
        assert_eq!(told, Told::Early);
    }

    #[switchy_async::test(start_paused = true)]
    async fn steps_that_end_after_the_plugins_were_told_do_not_wait_for_them() {
        let (start, registry) = start(Some(STEPS_LIMIT * 2), Ok(()));
        let mut run = Box::pin(registry.run());
        let told = switchy_async::select! {
            _ = &mut run => panic!("the step ended early"),
            told = start.time_to_tell() => told,
        };
        start.told(told);
        assert_eq!(start.until_told().await, Told::Early);
        run.await;
        start.steps_done().await;
    }
}
