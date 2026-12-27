//! A page whose network is a transport that does what the test says.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::scripted::ScriptedTransport;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{NetworkPolicy, PagePolicy, ResourceLimits, ScriptPolicy};
use bmux_html::{Document, HtmlEngine, NetworkHooks};

/// Answers what does not go beside the page.
struct Whole;

impl BlockingTransport for Whole {
    fn send_blocking(&self, _: HttpRequest) -> Result<HttpResponse, NetworkError> {
        Ok(HttpResponse::new(200, HeaderList::new(), "at once"))
    }
}

pub struct Page {
    pub net: ScriptedTransport,
    pub document: Document,
    pub woken: Arc<AtomicUsize>,
    now: Cell<u64>,
}

const SETUP: &str = "<script>
    window.out = [];
    const log = (what) => out.push(what);
    const failed = (error) => out.push(error.name + ': ' + error.message);
    const text = (bytes) => new TextDecoder().decode(bytes);
</script>";

impl Page {
    pub fn with(source: &str, limits: ResourceLimits) -> Self {
        #[cfg(feature = "native")]
        let engine = HtmlEngine::native();
        #[cfg(not(feature = "native"))]
        let engine = HtmlEngine::simulator();
        let net = ScriptedTransport::new();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let document = engine
            .with_network(NetworkHooks {
                transport: Some(Arc::new(Whole)),
                streaming: Some(Arc::new(net.clone())),
                wake: Some(Arc::new(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                })),
                ..NetworkHooks::default()
            })
            .load(
                &format!("{SETUP}{source}"),
                Some("https://page.test/dir/"),
                PagePolicy {
                    script: ScriptPolicy::On,
                    network: NetworkPolicy::Allow {
                        hosts: std::collections::BTreeSet::new(),
                    },
                    limits,
                },
            )
            .unwrap();
        Self {
            net,
            document,
            woken,
            now: Cell::new(0),
        }
    }

    pub fn new(script: &str) -> Self {
        Self::with(
            &format!("<script>{script}</script>"),
            ResourceLimits::default(),
        )
    }

    /// Ticks as long as something is due at `ms`.
    pub fn settle_at(&self, ms: u64) {
        self.now.set(ms);
        let now = Duration::from_millis(ms);
        for _ in 0..10_000 {
            match self.document.next_wake().unwrap() {
                Some(next) if next <= now => {
                    self.document.tick(now).unwrap();
                }
                _ => return,
            }
        }
        panic!("the page does not come to rest");
    }

    pub fn settle(&self) {
        self.settle_at(self.now.get());
    }

    pub fn eval(&self, script: &str) -> String {
        self.document.evaluate(script).unwrap()
    }

    /// What the page logged since the last call.
    pub fn out(&self) -> String {
        self.settle();
        self.eval("out.splice(0).join('|')")
    }
}
