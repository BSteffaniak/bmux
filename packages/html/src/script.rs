//! Host hooks for scripted pages: bridge objects, the console sink, and web
//! storage. These are engine-neutral; any
//! [`crate::ScriptEngine`] honors them.

use std::sync::Arc;

use crate::WebStorage;
use crate::models::ConsoleMessage;

/// Answers bridge calls synchronously.
pub trait HostBridge: Send + Sync {
    /// Handle `window.<global>.<method>(value)`. `payload` is the argument as
    /// JSON (`null` when absent). The returned JSON (if any) is the call's
    /// result in the page.
    fn call(&self, global: &str, method: &str, payload: &str) -> Option<String>;
}

/// A global object pages call into the host through, such as `window.host`.
///
/// Every call is reported as an [`crate::models::Activation::HostMessage`]
/// (from [`crate::Document::dispatch`] or [`crate::Document::take_activations`]);
/// a handler, when set, also answers synchronously.
#[derive(Clone)]
pub struct BridgeConfig {
    /// The global's name (an identifier such as `host`).
    pub global: String,
    /// The methods it has.
    pub methods: Vec<String>,
    /// Answers calls synchronously.
    pub handler: Option<Arc<dyn HostBridge>>,
}

impl std::fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeConfig")
            .field("global", &self.global)
            .field("methods", &self.methods)
            .field("handler", &self.handler.is_some())
            .finish()
    }
}

impl BridgeConfig {
    /// A bridge object named `global` with `methods`.
    #[must_use]
    pub fn new(
        global: impl Into<String>,
        methods: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            global: global.into(),
            methods: methods.into_iter().map(Into::into).collect(),
            handler: None,
        }
    }

    /// Answer calls synchronously with `handler`.
    #[must_use]
    pub fn with_handler(mut self, handler: Arc<dyn HostBridge>) -> Self {
        self.handler = Some(handler);
        self
    }
}

/// Receives console output (and engine diagnostics) as it is logged.
pub trait ConsoleSink: Send + Sync {
    /// One message from the document whose base URL is `base`.
    fn message(&self, base: &str, message: &ConsoleMessage);
}

/// The host hooks scripts use.
#[derive(Clone, Default)]
pub struct ScriptHooks {
    /// Bridge objects installed as globals.
    pub bridges: Vec<BridgeConfig>,
    /// Receives console output.
    pub console: Option<Arc<dyn ConsoleSink>>,
    /// What `localStorage` is in; without it, it lasts as long as the document.
    pub storage: Option<Arc<WebStorage>>,
    /// What `sessionStorage` is in; without it, it lasts as long as the document.
    pub session_storage: Option<Arc<WebStorage>>,
}

impl std::fmt::Debug for ScriptHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptHooks")
            .field("bridges", &self.bridges)
            .field("console", &self.console.is_some())
            .field("storage", &self.storage)
            .field("session_storage", &self.session_storage)
            .finish()
    }
}
