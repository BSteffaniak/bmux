//! Ordered startup steps a host runs once, after its plugins are active and
//! before it reports itself ready.
//!
//! The host owns the run; steps own their policy. A failed step is reported
//! and the remaining steps still run: startup steps (a restore from saved
//! state, for example) may degrade, they never stop the host.
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

/// One startup step.
pub trait StartupStep: Send + Sync {
    fn id(&self) -> &str;
    fn run(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>;
}

#[derive(Default)]
struct State {
    steps: Vec<Arc<dyn StartupStep>>,
    started: bool,
}

/// Instance-scoped startup registry, retained in the host state registry.
#[derive(Clone, Default)]
pub struct StartupRegistry(Arc<Mutex<State>>);

impl StartupRegistry {
    /// Register a step before startup runs.
    ///
    /// # Errors
    /// Rejects duplicate identities, poisoned state, or late registration.
    pub fn register(&self, step: Arc<dyn StartupStep>) -> Result<(), String> {
        let mut state = self.0.lock().map_err(|_| "startup registry poisoned")?;
        if state.started {
            return Err("startup already ran".into());
        }
        if state
            .steps
            .iter()
            .any(|existing| existing.id() == step.id())
        {
            return Err(format!("duplicate startup step: {}", step.id()));
        }
        state.steps.push(step);
        Ok(())
    }

    /// Run every step once, in registration order, and report each failure.
    /// Later calls run nothing.
    pub async fn run(&self) -> Vec<String> {
        let steps = {
            let Ok(mut state) = self.0.lock() else {
                return vec!["startup registry poisoned".into()];
            };
            if state.started {
                return Vec::new();
            }
            state.started = true;
            std::mem::take(&mut state.steps)
        };
        let mut failures = Vec::new();
        for step in steps {
            switchy_log::info!(step = step.id(), "startup step started");
            if let Err(error) = step.run().await {
                switchy_log::warn!(step = step.id(), %error, "startup step failed");
                failures.push(format!("{}: {error}", step.id()));
            }
        }
        failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Step(&'static str, Arc<Mutex<Vec<&'static str>>>, bool);
    impl StartupStep for Step {
        fn id(&self) -> &str {
            self.0
        }
        fn run(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
            let (id, calls, fail) = (self.0, Arc::clone(&self.1), self.2);
            Box::pin(async move {
                calls.lock().unwrap().push(id);
                if fail { Err("injected".into()) } else { Ok(()) }
            })
        }
    }

    #[switchy_async::test]
    async fn steps_run_once_in_order_and_failures_do_not_stop_the_rest() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let registry = StartupRegistry::default();
        registry
            .register(Arc::new(Step("first", Arc::clone(&calls), true)))
            .unwrap();
        registry
            .register(Arc::new(Step("second", Arc::clone(&calls), false)))
            .unwrap();
        assert!(
            registry
                .register(Arc::new(Step("second", Arc::clone(&calls), false)))
                .is_err()
        );
        assert_eq!(registry.run().await, ["first: injected"]);
        assert_eq!(*calls.lock().unwrap(), ["first", "second"]);
        assert_eq!(registry.run().await, Vec::<String>::new());
        assert!(
            registry
                .register(Arc::new(Step("late", Arc::clone(&calls), false)))
                .is_err()
        );
        assert_eq!(calls.lock().unwrap().len(), 2);
    }
}
