//! The prelude's definitions / attach split: the definitions stage (what a realm image would
//! capture once per process) calls only natives that do not read the document, the same ones
//! in the same order for every document; what the document decides is read in the attach
//! stage.

#![cfg(all(
    debug_assertions,
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::Arc;

use bmux_html::models::{PagePolicy, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};
use bmux_web_api::probe::{Stage, native_calls};

/// Natives the definitions stage may call: engine-wide flags (part of a realm image's key)
/// and the bindings recording the prelude's own objects (a realm image snapshots what they
/// record). None of them reads the document.
const DEFINITION_NATIVES: &[&str] = &[
    // Engine-wide flags.
    "hostsEvents",
    "wrapperTable",
    // The bindings learning the prelude's prototypes, classes and hidden symbols.
    "init",
    "accessors",
    "reflect",
    "htmlClass",
    "install",
    "classes",
    // A part of the prelude in a file of its own (`Intl`, where the engine has none).
    "module",
    // The names of the classes of the web's streams.
    "streams",
];

fn assets(request: &AssetRequest) -> Option<Vec<u8>> {
    let body: &str = match request.url.as_str() {
        "https://other.test/child.html" => "<!doctype html><p>child</p>",
        _ => return None,
    };
    Some(body.as_bytes().to_vec())
}

/// The natives each stage of setting up the last document called.
fn stages() -> (Vec<&'static str>, Vec<&'static str>) {
    let calls = native_calls();
    let of = |stage| {
        calls
            .iter()
            .filter(|(s, _)| *s == stage)
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
    };
    (of(Stage::Definitions), of(Stage::Attach))
}

fn load(engine: HtmlEngine, source: &str, base: &str) -> bmux_html::Document {
    let document = engine
        .with_resolver(Arc::new(assets))
        .load(source, Some(base), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    document
}

/// Documents set up concurrently would share the log: one suite at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

macro_rules! stages_suite {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            #[test]
            fn definitions_read_nothing_of_the_document() {
                let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let first = load($engine, "<p>x</p>", "https://app.test/site/");
                let (definitions, attach) = stages();
                for name in &definitions {
                    assert!(
                        DEFINITION_NATIVES.contains(name),
                        "the definitions stage calls `{name}`, which may read the document"
                    );
                }
                for name in ["documentUrl", "inheritedBase", "frameOrigin", "document"] {
                    assert!(attach.contains(&name), "attach reads {name}: {attach:?}");
                }
                assert_eq!(
                    eval(
                        &first,
                        "[location.href, document.baseURI, origin, document instanceof Document,
                          document.nodeType, performance.getEntriesByType('navigation').length,
                          performance.getEntries()[0].name, performance.timeOrigin > 0,
                          Math.abs(Date.now() - performance.timeOrigin) < 1e7,
                          history.length].join()"
                    ),
                    "https://app.test/site/,https://app.test/site/,https://app.test,true,9,1,\
                     https://app.test/site/,true,true,1"
                );

                // Another origin, and a frame that inherits its parent's base: the same
                // definitions, call for call.
                let second = load(
                    $engine,
                    "<iframe id=f srcdoc='<p>in</p>'></iframe>",
                    "https://other.test/page.html",
                );
                assert_eq!(stages().0, definitions);
                assert_eq!(
                    eval(&second, "[origin, document.baseURI].join()"),
                    "https://other.test,https://other.test/page.html"
                );
                // Frames are realms of the page's heap (`bmux_js`; QuickJS has none).
                #[cfg(feature = "bmux_js")]
                {
                    assert_eq!(
                        eval(
                            &second,
                            "const w = document.getElementById('f').contentWindow;
                             [w.location.href, w.document.baseURI, w.origin,
                              w.performance.getEntriesByType('navigation').length].join()"
                        ),
                        "about:srcdoc,https://other.test/page.html,https://other.test,1"
                    );
                    // The frame's set up was the last.
                    let (frame_definitions, frame_attach) = stages();
                    assert_eq!(frame_definitions, definitions);
                    assert!(frame_attach.contains(&"inheritedBase"));
                }
                // Attaching again changes nothing.
                assert_eq!(
                    eval(&first, "__bmux.attach(); [location.href, history.length, performance.getEntriesByType('navigation').length].join()"),
                    "https://app.test/site/,1,1"
                );
            }
        }
    };
}

#[cfg(feature = "simulator")]
stages_suite!(simulator, HtmlEngine::simulator());
#[cfg(feature = "native")]
stages_suite!(native, HtmlEngine::native());
