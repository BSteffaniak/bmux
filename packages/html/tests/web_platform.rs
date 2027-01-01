//! The SPA essentials of `bmux_web_api`, run against every enabled DOM
//! backend: script ordering and modules, microtask checkpoints, the event
//! model, the history API and location, `URL`, encoding, custom elements,
//! fetch and XHR with abort, and message channels.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::Arc;
use std::time::Duration;

use bmux_html::models::{Activation, CellPoint, InputEvent, PagePolicy, Viewport};
use bmux_html::{AssetRequest, HistoryPlace, HtmlEngine, SavedState, WebStorage};

const BASE: &str = "https://app.test/site/";

fn assets(request: &AssetRequest) -> Option<Vec<u8>> {
    let body: &str = match request.url.as_str() {
        "https://app.test/site/order/external.js" => {
            "window.order.push('external:' + (document.currentScript && document.currentScript.id));"
        }
        "https://app.test/site/order/async.js" => "window.order.push('async');",
        "https://app.test/site/order/defer.js" => {
            "window.order.push('defer:' + document.readyState);"
        }
        "https://app.test/site/order/module.js" => {
            "import { tag } from './lib/tag.js'; window.order.push(tag('module') + ':' + (document.currentScript === null));"
        }
        "https://app.test/site/order/lib/tag.js" => "export const tag = (x) => '[' + x + ']';",
        "https://app.test/site/vendor/greet.mjs" => {
            "export default function greet(n) { return 'hi ' + n; }"
        }
        "https://app.test/site/vendor/util/pad.mjs" => "export const pad = (s) => '<' + s + '>';",
        "https://app.test/site/late.mjs" => "export const late = 'late';",
        "https://app.test/site/data.json" => r#"{"items":[1,2,3]}"#,
        _ => return None,
    };
    Some(body.as_bytes().to_vec())
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

/// Run due timers until nothing is scheduled (document time advances 1 ms per
/// round).
fn settle(document: &bmux_html::Document) {
    for ms in 1..200 {
        document.tick(Duration::from_millis(ms)).unwrap();
        if document.next_wake().unwrap().is_none() {
            break;
        }
    }
}

fn cell_of(document: &bmux_html::Document, id: &str) -> CellPoint {
    let id = id.to_string();
    document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            let node = page.element_by_id(&id).expect("element");
            let rect = page.node_rect(node).expect("laid out");
            CellPoint::new(rect.col, rect.row)
        })
        .unwrap()
}

macro_rules! web_platform_suite {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn load(source: &str) -> bmux_html::Document {
                let engine: HtmlEngine = $engine;
                engine
                    .with_resolver(Arc::new(assets))
                    .load(source, Some(BASE), PagePolicy::default())
                    .expect("load")
            }

            #[test]
            fn hidden_pages_keep_timers_and_pause_animation_frames() {
                let document = load(
                    r#"<body><script>window.log = [];
                    setTimeout(() => log.push('timer'), 5);
                    requestAnimationFrame(() => log.push('frame'));</script></body>"#,
                );
                document.set_hidden(true).unwrap();
                document.tick(Duration::from_millis(50)).unwrap();
                assert_eq!(eval(&document, "log.join()"), "timer");
                document.set_hidden(false).unwrap();
                document.tick(Duration::from_millis(60)).unwrap();
                assert_eq!(eval(&document, "log.join()"), "timer,frame");
            }

            #[test]
            fn linked_pages_exchange_messages_through_the_host() {
                use bmux_html::models::WindowEvent;
                let opener = load(
                    r#"<body><script>window.got = [];
                    addEventListener('message', (e) => got.push(JSON.stringify([e.data instanceof Map ? [...e.data] : e.data, e.origin, e.source === popup])));
                    window.popup = window.open('popup.html');
                    popup.postMessage({ a: [1, new Date(0), undefined], n: -0 }, '*');
                    </script></body>"#,
                );
                let opened = load(
                    r#"<body><script>window.got = [];
                    addEventListener('message', (e) => { got.push([e.data.a[1] instanceof Date, 1 / e.data.n, e.data.a.length, e.source === opener, e.origin].join()); e.source.postMessage(new Map([['k', 'v']]), '*'); });
                    </script></body>"#,
                );
                let posts = |document: &bmux_html::Document| {
                    document
                        .take_activations()
                        .unwrap()
                        .into_iter()
                        .filter_map(|a| match a {
                            Activation::OpenWindow { handle, .. } => Some((handle, String::new(), String::new())),
                            Activation::PostMessage { handle, data, target_origin } => Some((handle, data, target_origin)),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                let from_opener = posts(&opener);
                assert_eq!(from_opener.len(), 2, "{from_opener:?}");
                let (handle, data, target_origin) = from_opener[1].clone();
                assert_eq!((handle, target_origin.as_str()), (1, "*"));
                // The daemon links the pages: the new one learns its opener, then gets the message.
                assert_eq!(eval(&opened, "String(window.opener)"), "null");
                opened.window_event(WindowEvent::Opened).unwrap();
                opened
                    .window_event(WindowEvent::Message { handle: 0, data, origin: "https://app.test".into(), target_origin })
                    .unwrap();
                assert_eq!(eval(&opened, "got.join(' ')"), "true,-Infinity,3,true,https://app.test");
                let replies = posts(&opened);
                let (reply_handle, reply, reply_origin) = replies[0].clone();
                assert_eq!(reply_handle, 0);
                opener
                    .window_event(WindowEvent::Message { handle: 1, data: reply, origin: "https://app.test".into(), target_origin: reply_origin })
                    .unwrap();
                // A target origin the page does not have drops the message.
                opener
                    .window_event(WindowEvent::Message { handle: 1, data: "1".into(), origin: "https://app.test".into(), target_origin: "https://other.test".into() })
                    .unwrap();
                opener.window_event(WindowEvent::Closed { handle: 1 }).unwrap();
                assert_eq!(
                    eval(&opener, "got.join(' ') + ' ' + popup.closed"),
                    r#"[[["k","v"]],"https://app.test",true] true"#
                );
            }

            #[test]
            fn window_open_and_blank_links_ask_the_host_for_new_tabs() {
                let document = load(
                    r#"<body><a id=blank href="next.html" target="_blank">new</a>
                    <a id=named href="next.html" target="docs" rel="opener">named</a>
                    <script>window.opened = [
                      window.open('popup.html') !== null,
                      window.open('popup.html', 'w2', 'noopener') === null,
                      window.open('', '_blank').closed,
                    ];</script></body>"#,
                );
                assert_eq!(eval(&document, "opened.join()"), "true,true,false");
                let opens = |activations: Vec<Activation>| {
                    activations
                        .into_iter()
                        .filter_map(|a| match a {
                            Activation::OpenWindow { href, target, noopener, .. } => {
                                Some(format!("{href}|{target}|{noopener}"))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    opens(document.take_activations().unwrap()),
                    [
                        "https://app.test/site/popup.html|_blank|false",
                        "https://app.test/site/popup.html|w2|true",
                        "|_blank|false",
                    ]
                );
                let _ = document.layout(Viewport::new(40, 10));
                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "blank") })
                    .unwrap();
                assert_eq!(opens(outcome.activations), ["https://app.test/site/next.html|_blank|true"]);
                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "named") })
                    .unwrap();
                assert_eq!(opens(outcome.activations.clone()), ["https://app.test/site/next.html|docs|false"]);
                // A link with an opener gets a window handle for the new context.
                assert!(
                    outcome.activations.iter().any(|a| matches!(a, Activation::OpenWindow { noopener: false, handle, .. } if *handle > 0)),
                    "{:?}",
                    outcome.activations
                );
            }

            #[test]
            fn scripts_run_in_parser_order_with_async_defer_and_modules() {
                let document = load(
                    r#"<!doctype html><html><head><script>
                        window.order = [];
                        document.addEventListener('readystatechange', () => order.push('state:' + document.readyState));
                        document.addEventListener('DOMContentLoaded', () => order.push('dcl'));
                        window.addEventListener('load', () => order.push('load'));
                    </script>
                    <script type="module">window.order.push('inline-module');</script>
                    <script defer src="order/defer.js"></script>
                    <script async src="order/async.js"></script>
                    <script type="module" src="order/module.js"></script>
                    <script id="ext" src="order/external.js"></script>
                    <script type="text/x-template">window.order.push('never');</script>
                    <script nomodule>window.order.push('nomodule');</script>
                    <script id="last">window.order.push('inline:' + document.currentScript.id + ':' + document.readyState);</script>
                    </head><body></body></html>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(
                    eval(&document, "order.join(' ')"),
                    "external:ext inline:last:loading async state:interactive inline-module \
                     defer:interactive [module]:true dcl state:complete load"
                );
            }

            #[test]
            fn import_maps_map_bare_specifiers_and_dynamic_import_loads_later() {
                let document = load(
                    r#"<body><script type="importmap">
                        {"imports": {"greet": "./vendor/greet.mjs", "util/": "./vendor/util/"}}
                    </script>
                    <script type="module">
                        import greet from 'greet';
                        import { pad } from 'util/pad.mjs';
                        window.result = pad(greet('there'));
                        window.dynamic = 'pending';
                        import('./late.mjs').then((m) => { window.dynamic = m.late; });
                        import('nowhere').catch((e) => { window.failed = e.constructor.name; });
                    </script>
                    <script>
                        window.fromClassic = 'pending';
                        import('greet').then((m) => { window.fromClassic = m.default('classic'); });
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(
                    eval(&document, "[result, dynamic, failed, fromClassic].join(',')"),
                    "<hi there>,late,TypeError,hi classic"
                );
                // A module that throws is reported, and the page goes on.
                eval(&document, "document.body.append(Object.assign(document.createElement('script'), { type: 'module', textContent: 'throw new Error(\"module boom\")' }))");
                let console = document.take_console().unwrap();
                assert!(
                    console.iter().any(|m| m.text.contains("module boom")),
                    "{console:?}"
                );
            }

            /// (What it logs is what Chromium logs.)
            #[test]
            fn an_import_map_does_not_end_scripts_that_stop_the_parser() {
                let document = load(
                    r#"<body><script>
                    window.log = []; const n = () => document.querySelectorAll('p').length;
                    log.push('one ' + n());</script><p>1</p>
                    <script type="importmap">{"imports": {"lib": "./late.mjs"}}</script><p>2</p>
                    <script>log.push('two ' + n() + ' ' + document.readyState); document.write('<p>w</p>');</script><p>3</p>
                    <script type="module">import { late } from 'lib'; log.push('module ' + late + ' ' + n() + ' ' + document.readyState);</script>
                    <script>log.push('three ' + n() + ' ' + !!document.getElementById('z')); import('lib').then((m) => log.push('dynamic ' + m.late));</script><p id=z>4</p></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(
                    eval(&document, "log.join()"),
                    "one 0,two 2 loading,three 4 false,dynamic late,module late 5 interactive"
                );
                assert_eq!(
                    eval(&document, "[...document.querySelectorAll('p')].map((p) => p.textContent).join('')"),
                    "12w34"
                );
            }

            #[test]
            fn microtasks_run_after_each_listener_of_a_host_event() {
                let document = load(
                    r#"<body><button id="b">go</button><script>
                        window.log = [];
                        const b = document.getElementById('b');
                        b.addEventListener('click', () => { log.push('one'); Promise.resolve().then(() => log.push('micro-one')); });
                        b.addEventListener('click', () => { log.push('two'); queueMicrotask(() => log.push('micro-two')); });
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "b") })
                    .unwrap();
                assert_eq!(eval(&document, "log.join(',')"), "one,micro-one,two,micro-two");
                // A script-dispatched event runs its listeners with the script still on
                // the stack: microtasks wait until it returns.
                assert_eq!(
                    eval(&document, "log = []; b.click(); log.push('after'); log.join(',')"),
                    "one,two,after"
                );
                assert_eq!(eval(&document, "log.join(',')"), "one,two,after,micro-one,micro-two");
            }

            #[test]
            fn events_support_options_constructors_and_custom_events() {
                let document = load(
                    r#"<body><div id="outer"><span id="inner">x</span></div><script>
                        window.seen = [];
                        const outer = document.getElementById('outer');
                        const inner = document.getElementById('inner');
                        const ac = new AbortController();
                        outer.addEventListener('ping', (e) => seen.push('capture:' + e.eventPhase), { capture: true });
                        outer.addEventListener('ping', (e) => seen.push('once'), { once: true });
                        outer.addEventListener('ping', (e) => { e.preventDefault(); seen.push('passive:' + e.defaultPrevented); }, { passive: true });
                        outer.addEventListener('ping', () => seen.push('aborted'), { signal: ac.signal });
                        ac.abort();
                        outer.addEventListener('ping', { handleEvent(e) { seen.push('object:' + e.detail.n); } });
                        const ev = new CustomEvent('ping', { bubbles: true, cancelable: true, detail: { n: 7 } });
                        window.first = inner.dispatchEvent(ev);
                        inner.dispatchEvent(new CustomEvent('ping', { bubbles: true, detail: { n: 8 } }));
                        window.kinds = [
                          new MouseEvent('click', { clientX: 3, button: 2 }).button,
                          new KeyboardEvent('keydown', { key: 'a' }).code === '',
                          new FocusEvent('focus').relatedTarget,
                          new InputEvent('input', { data: 'z', inputType: 'insertText' }).inputType,
                          new Event('x') instanceof Event,
                          new WheelEvent('wheel', { deltaY: 3 }).deltaY,
                        ].join('|');
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(
                    eval(&document, "seen.join(',')"),
                    "capture:1,once,passive:false,object:7,capture:1,passive:false,object:8"
                );
                assert_eq!(eval(&document, "first"), "true");
                assert_eq!(eval(&document, "kinds"), "2|true||insertText|true|3");
            }

            #[test]
            fn history_push_replace_and_traversal_fire_popstate_and_hashchange() {
                let document = load(
                    r##"<body><a id="frag" href="#/active">active</a> <a id="away" href="/elsewhere">away</a><script>
                        window.events = [];
                        addEventListener('popstate', (e) => events.push('pop:' + JSON.stringify(e.state) + ':' + location.pathname));
                        addEventListener('hashchange', (e) => events.push('hash:' + new URL(e.oldURL).hash + '>' + new URL(e.newURL).hash));
                    </script></body>"##,
                );
                let _ = document.layout(Viewport::new(60, 10));
                assert_eq!(eval(&document, "location.href"), BASE);
                eval(&document, "history.pushState({ page: 1 }, '', 'one?x=1')");
                assert_eq!(eval(&document, "[location.pathname, location.search, history.length, history.state.page].join(',')"), "/site/one,?x=1,2,1");
                assert_eq!(document.location().unwrap(), "https://app.test/site/one?x=1");
                eval(&document, "history.replaceState({ page: 2 }, '', '/site/two')");
                assert_eq!(eval(&document, "[document.URL, history.length].join(',')"), "https://app.test/site/two,2");
                assert_eq!(
                    eval(&document, "try { history.pushState(null, '', 'https://other.test/'); 'pushed' } catch (e) { e.name }"),
                    "SecurityError"
                );
                eval(&document, "history.back()");
                assert_eq!(eval(&document, "events.length"), "0", "traversal is a task");
                settle(&document);
                assert_eq!(eval(&document, "events.join(' ')"), "pop:null:/site/");
                eval(&document, "history.forward()");
                settle(&document);
                assert_eq!(eval(&document, "events.at(-1)"), "pop:{\"page\":2}:/site/two");
                // Fragment navigations stay in the document.
                eval(&document, "events = []; location.hash = 'top'");
                settle(&document);
                assert_eq!(eval(&document, "events.join(' ')"), "hash:>#top");
                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "frag") })
                    .unwrap();
                assert!(outcome.activations.is_empty(), "{outcome:?}");
                settle(&document);
                assert_eq!(eval(&document, "[location.hash, events.at(-1)].join(' ')"), "#/active hash:#top>#/active");
                assert_eq!(document.location().unwrap(), "https://app.test/site/two#/active");
                eval(&document, "history.back()");
                settle(&document);
                assert_eq!(eval(&document, "location.hash"), "#top");
                // Other documents are the host's to load.
                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "away") })
                    .unwrap();
                assert!(
                    outcome.activations.iter().any(|a| matches!(a, Activation::Link { href, .. } if href.ends_with("/elsewhere"))),
                    "{outcome:?}"
                );
                eval(&document, "location.assign('page.html?q=1')");
                assert_eq!(
                    document.take_activations().unwrap(),
                    vec![Activation::Navigate { href: "https://app.test/site/page.html?q=1".into(), replace: false }]
                );
            }

            #[test]
            fn the_host_knows_the_entries_and_goes_to_them() {
                let document = load(
                    r#"<body><script>window.events = [];
                    addEventListener('popstate', (e) => events.push('pop:' + JSON.stringify(e.state)));</script></body>"#,
                );
                settle(&document);
                assert_eq!(document.history_since(0).unwrap(), None);
                eval(&document, "history.pushState(1, '', 'one'); history.pushState(2, '', 'two')");
                let history = document.history_since(0).unwrap().unwrap();
                assert_eq!(history.urls, [BASE, "https://app.test/site/one", "https://app.test/site/two"]);
                assert_eq!((history.index, history.pushes), (2, 2));
                assert_eq!(document.history_since(history.changes).unwrap(), None);
                document.traverse(-1).unwrap();
                assert_eq!(eval(&document, "[location.pathname, events.join()].join(' ')"), "/site/one pop:1");
                let history = document.history_since(history.changes).unwrap().unwrap();
                assert_eq!((history.index, history.urls.len(), history.pushes), (1, 3, 2));
                // What is before and after them is the host's.
                eval(&document, "history.back()");
                settle(&document);
                eval(&document, "history.back()");
                settle(&document);
                assert_eq!(document.take_activations().unwrap(), vec![Activation::Traverse { delta: -1 }]);
                assert_eq!(eval(&document, "location.pathname"), "/site/");
                // Pages that go on at once, or ask for it, are not come back to.
                let asked = |source: &str| {
                    eval(&document, source);
                    document.take_activations().unwrap()
                };
                let href = || "https://app.test/site/next".to_string();
                assert_eq!(asked("location.href = 'next'"), vec![Activation::Navigate { href: href(), replace: false }]);
                assert_eq!(asked("location.replace('next')"), vec![Activation::Navigate { href: href(), replace: true }]);
                let hasty = load("<body><script>location.href = 'next'</script></body>");
                settle(&hasty);
                assert_eq!(hasty.take_activations().unwrap(), vec![Activation::Navigate { href: href(), replace: true }]);
            }

            #[test]
            fn scripts_see_where_the_view_of_the_document_is() {
                if stringify!($name) == "simulator" {
                    return; // (It lays out no boxes.)
                }
                let document = load(
                    r#"<body style="margin:0"><div style="height:1800px"></div><p id="low" style="margin:0;height:36px">low</p><div style="height:1800px"></div><script>window.log = [];
                    addEventListener('scroll', () => log.push(scrollY));</script></body>"#,
                );
                let viewport = Viewport::new(60, 10);
                let show = |row: u32| {
                    document.set_root_window(Some(row..row + 10)).unwrap();
                    let _ = document.layout(viewport);
                };
                let cell = f64::from(viewport.cell_px.height);
                let _ = document.layout(viewport);
                show(0);
                settle(&document);
                let top = || eval(&document, "document.getElementById('low').getBoundingClientRect().top").parse::<f64>().unwrap();
                let low = top();
                assert!(low > 1000.0, "{low}");
                show(20);
                assert_eq!(eval(&document, "log.join()"), (20.0 * cell).to_string());
                assert!((top() - (low - 20.0 * cell)).abs() < 0.01);
                assert_eq!(
                    eval(&document, "[document.documentElement.scrollTop, document.getElementById('low').offsetTop].join()"),
                    format!("{},{low}", 20.0 * cell)
                );
                // Scripts scroll it, as far as it goes.
                eval(&document, "log = []; scrollTo(0, 100 * innerHeight); window.end = scrollY");
                let rect = document.take_reveal().unwrap().expect("somewhere to scroll to");
                let end = eval(&document, "end").parse::<f64>().unwrap();
                // (The last row may show less than a row of it.)
                assert_eq!(rect.row, (end / cell).ceil() as u32);
                assert!(end > 3000.0 && end < 3700.0, "{end}");
                assert!(rect.height > 10, "{rect:?}");
                settle(&document);
                assert_eq!(eval(&document, "log.join() === String(end)"), "true");
                eval(&document, "scrollBy(0, -innerHeight); scrollTo({ top: 0 }); scrollTo(0, 0)");
                assert_eq!(document.take_reveal().unwrap().map(|rect| rect.row), Some(0));
                // From a timer: the host hears that there is something to show.
                eval(&document, "setTimeout(() => scrollTo(0, 2000), 0)");
                std::thread::sleep(std::time::Duration::from_millis(5));
                assert!(!document.tick(std::time::Duration::ZERO).unwrap().is_clean());
                assert!(document.take_reveal().unwrap().is_some());
                // The host does not follow: scripts hear of it.
                show(20);
                assert_eq!(eval(&document, "scrollY"), (20.0 * cell).to_string());
            }

            #[test]
            fn the_view_is_where_scripts_measure_what_it_shows() {
                if stringify!($name) == "simulator" {
                    return; // (It lays out no boxes.)
                }
                // Lines are higher for scripts than the rows they are shown in.
                let lines = (0..200).fold(String::new(), |lines, i| lines + &format!("<p id=p{i}>Line</p>"));
                let document = load(&format!("{lines}<script>const top_of = (id) => document.getElementById(id).getBoundingClientRect().top;</script>"));
                let viewport = Viewport::new(60, 10);
                let _ = document.layout(viewport);
                let row_of = |id: &str| document.scroll_to_anchor(id).unwrap().unwrap().row;
                let show = |row: u32| {
                    document.set_root_window(Some(row..row + 10)).unwrap();
                    let _ = document.layout(viewport);
                };
                let number = |source: &str| eval(&document, source).parse::<f64>().unwrap();
                for id in ["p3", "p100", "p180"] {
                    show(row_of(id));
                    assert!(number(&format!("top_of('{id}')")).abs() <= 1.0, "{id}");
                    assert!(number("scrollY") > 0.0);
                    assert_eq!(eval(&document, &format!("document.elementFromPoint(4, top_of('{id}') + 4).id")), id);
                }
                // A script that scrolls to an element shows it.
                eval(&document, "scrollTo(0, scrollY + top_of('p50')); window.at = scrollY");
                let row = document.take_reveal().unwrap().unwrap().row;
                assert_eq!(row, row_of("p50"));
                show(row);
                assert_eq!(eval(&document, "[scrollY === at, Math.abs(top_of('p50')) <= 1].join()"), "true,true");
                // The end is the end for both.
                let rows = document.layout(viewport).rows;
                show(rows - 10);
                let end = "Math.round(innerHeight + scrollY - document.documentElement.scrollHeight)";
                assert!(number(end).abs() <= 1.0, "{}", number(end));
                show(0);
                eval(&document, "scrollTo(0, document.documentElement.scrollHeight)");
                assert_eq!(document.take_reveal().unwrap().unwrap().row, rows - 10);
                assert!(number(end).abs() <= 1.0, "{}", number(end));
            }

            #[test]
            fn observers_hear_what_comes_into_view() {
                if stringify!($name) == "simulator" {
                    return; // (It lays out no boxes.)
                }
                let document = load(
                    r#"<body style="margin:0"><p id="high">high</p><p id="none" style="display:none"></p><div style="height:1800px"></div><p id="low" style="height:36px">low</p><div style="height:1800px"></div><script>window.log = [];
                    const tell = (name) => (entries) => { for (const entry of entries) log.push(name + entry.target.id + ':' + entry.isIntersecting); };
                    const near = new IntersectionObserver(tell('near '), { rootMargin: '300% 0px' });
                    const seen = new IntersectionObserver(tell(''));
                    window.look = () => { for (const id of ['high', 'low', 'none']) seen.observe(document.getElementById(id)); near.observe(document.getElementById('low')); };</script></body>"#,
                );
                let viewport = Viewport::new(60, 10);
                let low = (1800 / u32::from(viewport.cell_px.height)).saturating_sub(5);
                let told = |row: Option<u32>| {
                    document.set_root_window(row.map(|row| row..row + 10)).unwrap();
                    let _ = document.layout(viewport);
                    settle(&document);
                    eval(&document, "log.splice(0).join()")
                };
                assert_eq!(told(Some(0)), "");
                eval(&document, "look()");
                assert_eq!(told(Some(0)), "high:true,low:false,none:false,near low:false");
                assert_eq!(told(Some(0)), "");
                assert_eq!(told(Some(low - 20)), "high:false,near low:true");
                assert_eq!(told(Some(low)), "low:true");
                // Without a view, all there is counts as seen.
                assert_eq!(told(None), "high:true");
                assert_eq!(eval(&document, "near.rootMargin + ' ' + seen.thresholds"), "300% 0px 300% 0px 0");
                assert_eq!(
                    eval(&document, "try { new IntersectionObserver(() => {}, { rootMargin: '1em' }) } catch (e) { e.name }"),
                    "SyntaxError"
                );
            }

            #[test]
            fn observers_look_at_what_scroll_containers_show() {
                if stringify!($name) == "simulator" {
                    return; // (It lays out no boxes.)
                }
                let document = load(
                    r#"<body style="margin:0"><div id="box" style="height:90px;overflow:auto"><div style="height:900px"></div><p id="in" style="margin:0;height:36px">in</p></div><p id="out">out</p><script>window.log = [];
                    const tell = (name) => (entries) => { for (const entry of entries) log.push(name + entry.target.id + ':' + entry.intersectionRatio); };
                    const box = document.getElementById('box'), inner = document.getElementById('in');
                    new IntersectionObserver(tell('')).observe(inner);
                    const within = new IntersectionObserver(tell('box '), { root: box, threshold: [1, 0.5] });
                    within.observe(inner); within.observe(document.getElementById('out'));</script></body>"#,
                );
                let told = || {
                    let _ = document.layout(Viewport::new(60, 10));
                    settle(&document);
                    eval(&document, "log.splice(0).join()")
                };
                assert_eq!(told(), "in:0,box in:0,box out:0");
                eval(&document, "box.scrollTop = 900");
                assert_eq!(told(), "in:1,box in:1");
            }

            #[test]
            fn a_page_can_be_left_and_come_back_to() {
                const LOG: &str = r#"<body><script>window.log = [];
                    for (const type of ['pagehide', 'pageshow']) addEventListener(type, (e) => log.push(type + ':' + e.persisted));
                    document.addEventListener('visibilitychange', () => log.push(document.visibilityState));
                    "#;
                let load_log = |more: &str| {
                    let document = load(&format!("{LOG}{more}</script></body>"));
                    settle(&document);
                    eval(&document, "log = []");
                    document
                };
                let document = load_log("setTimeout(() => log.push('timer'), 1000);");
                assert!(document.leave(true).unwrap());
                assert_eq!(eval(&document, "log.join()"), "pagehide:true,hidden");
                document.come_back().unwrap();
                document.tick(Duration::from_secs(2)).unwrap();
                assert_eq!(eval(&document, "log.join()"), "pagehide:true,hidden,visible,pageshow:true,timer");
                // A host that does not keep it says so.
                let document = load_log("onunload = () => log.push('unload');");
                assert!(!document.leave(false).unwrap());
                assert_eq!(eval(&document, "log.join()"), "pagehide:false,hidden,unload");
                // Who listens for `unload` does not expect to come back.
                for listens in [
                    "addEventListener('unload', () => log.push('unload'));",
                    "onunload = () => log.push('unload');",
                    "document.body.setAttribute('onunload', 'log.push(\"unload\")');",
                ] {
                    let document = load_log(listens);
                    assert!(!document.leave(true).unwrap(), "{listens}");
                    assert_eq!(eval(&document, "log.join()"), "pagehide:false,hidden,unload");
                }
                let document = load_log("open('popup.html');");
                assert!(!document.leave(true).unwrap());
                let document = load_log("const no = () => {}; addEventListener('unload', no); removeEventListener('unload', no);");
                assert!(document.leave(true).unwrap());
            }

            #[test]
            fn what_a_page_keeps_with_its_history_entries_is_there_when_one_loads_again() {
                let document = load("<body></body>");
                let place = HistoryPlace { before: 2, after: 1, ..HistoryPlace::default() };
                document.set_history(place.clone()).unwrap();
                assert_eq!(eval(&document, "[history.length, history.state, history.scrollRestoration].join()"), "4,,auto");
                eval(&document, "history.replaceState({ at: new Date(5) }, ''); history.scrollRestoration = 'nonsense'");
                let changes = document.history_since(0).unwrap().expect("a change").changes;
                eval(&document, "history.scrollRestoration = 'manual'; history.scrollRestoration = 'manual'");
                let changed = document.history_since(changes).unwrap().expect("a change");
                assert_eq!(changed.changes, changes + 1);
                eval(&document, "history.pushState(null, '', '#a')");
                // (What came after it is gone.)
                assert_eq!(eval(&document, "history.length"), "4");
                let saved = document.saved_states().unwrap();
                assert_eq!(saved.len(), 2);
                assert!(saved[0].state.is_some() && saved[1].state.is_none());
                assert!(!saved[0].restores_scroll && !saved[1].restores_scroll);
                // Who comes back to a page that was kept says where it is now, no more.
                document.set_history(HistoryPlace { after: 5, ..place.clone() }).unwrap();
                assert_eq!(eval(&document, "[history.length, history.scrollRestoration].join()"), "9,manual");

                let again = load("<body></body>");
                again.set_history(HistoryPlace { saved: saved[0].clone(), ..place.clone() }).unwrap();
                assert_eq!(eval(&again, "[history.state.at.getTime(), history.scrollRestoration].join()"), "5,manual");
                // What nobody can read is no state.
                let broken = SavedState { state: Some("{".to_string()), restores_scroll: true };
                let again = load("<body></body>");
                again.set_history(HistoryPlace { saved: broken, ..place }).unwrap();
                assert_eq!(eval(&again, "String(history.state)"), "null");
            }

            #[test]
            fn collections_are_live_and_no_arrays() {
                let document = load("<form name=login id=f><input name=user value=ann><input type=radio name=size value=s><input type=radio name=size value=m checked><select name=pick><option>a<option selected>b</select></form><ul id=list><li class='x y'>1</li><li id=two>2</li></ul><script>'use strict';
                    window.log = []; const say = (...all) => log.push(all.join(' ')), $ = (id) => document.getElementById(id), list = $('list'), two = $('two'), f = $('f');
                    const items = document.getElementsByTagName('li'), xs = document.getElementsByClassName('y x'), kids = list.children, nodes = list.childNodes, all = document.querySelectorAll('li');
                    say(items.length, xs.length, kids.length, nodes.length, all.length);
                    list.append(document.createElement('li')); list.lastChild.className = 'y x z';
                    say(items.length, xs.length, kids.length, nodes.length, all.length, kids === list.children, nodes === list.childNodes);
                    say([...kids].length, Array.from(items).length, [].concat(all).length, Array.isArray(items), Array.prototype.slice.call(items, 1).length, Object.keys(items), 3 in items, 1 in items);
                    say(items.two === two, items.namedItem('two') === two, items.nope, 'two' in items, items.item(7), items[7], typeof items.map, typeof all.forEach, typeof items.forEach);
                    let caught = ''; try { items[0] = null; } catch (e) { caught = e.name; } say(caught, items[0].textContent, delete items.nope);
                    const seen = []; for (const li of items) { seen.push(li.textContent); if (seen.length === 1) items[1].remove(); } say(seen.join('/'), items.length);
                    while (kids.length) kids[0].remove(); say(items.length, xs.length, nodes.length);
                    say(document.forms.login === f, document.forms[0] === f, f.user.value, f.elements.size.value, f.size.length, f.length, f.nope, f.elements.item(0).name, f.tagName);
                    const pick = f.pick; pick.options.length = 1; pick.options.add(new Option('c')); pick.options[1].selected = true; say(pick.options.selectedIndex, pick.length, pick.value, pick.selectedOptions.length, pick.options[0].index);
                    const attributes = f.attributes; say(attributes.length, attributes.name.value, attributes[1].name, attributes.getNamedItem('id').value);
                    say(Object.prototype.toString.call(items), items instanceof HTMLCollection, all instanceof NodeList, JSON.stringify(Object.getOwnPropertyDescriptor(document.forms, 0) !== undefined), f.elements.size instanceof RadioNodeList);
                </script>");
                assert_eq!(
                    eval(&document, "log.join('\\n')"),
                    "2 1 2 2 2\n3 2 3 3 2 true true\n3 3 1 false 2 0,1,2 false true\ntrue true  true   undefined function undefined\nTypeError 1 true\n1/ 2\n0 0 0\ntrue true ann m 2 4  user FORM\n1 2 c 1 0\n2 login id f\n[object HTMLCollection] true true true true"
                );
            }

            #[test]
            fn observers_hear_of_a_change_once() {
                let document = load("<div id=d><i>1</i><b>2</b><u>3</u></div><p id=p></p><script>'use strict';
                    window.log = []; const $ = (id) => document.getElementById(id), d = $('d'), p = $('p');
                    const name = (n) => n === null ? '-' : n.nodeType === 3 ? n.data : n.localName, names = (all) => [...all].map(name).join('');
                    const seen = new MutationObserver(() => {}); seen.observe(document, { childList: true, subtree: true });
                    const say = (what, change) => { change(); log.push(what + ': ' + seen.takeRecords().map((r) => [name(r.target), names(r.addedNodes), names(r.removedNodes), name(r.previousSibling), name(r.nextSibling)].join()).join(' ')); };
                    const made = (...tags) => tags.map((tag) => document.createElement(tag));
                    say('append', () => d.append('x', ...made('s'))); say('prepend', () => d.prepend(...made('q', 'em')));
                    say('move', () => p.append(d.firstChild, d.lastChild)); say('before', () => d.children[1].before('y', d.firstChild));
                    say('after', () => d.firstChild.after(d.firstChild.nextSibling, 'z')); say('with', () => d.lastChild.replaceWith('w', ...made('tt')));
                    say('one', () => d.lastChild.replaceWith(made('kbd')[0])); say('child', () => d.replaceChild(d.lastChild, d.firstChild));
                    say('remove', () => d.childNodes[1].remove()); say('all', () => p.replaceChildren('1', '2')); say('none', () => p.replaceChildren()); say('nothing', () => p.replaceChildren());
                    const f = document.createDocumentFragment(); f.append(...made('a', 'b')); say('fragment', () => p.appendChild(f)); log.push(f.childNodes.length, d.innerHTML, p.innerHTML);
                </script>");
                assert_eq!(eval(&document, "log.join('\\n')"), "append: div,xs,,u,-\nprepend: div,qem,,-,i\nmove: div,,q,-,em div,,s,x,- p,qs,,-,-\nbefore: div,,em,-,i div,yem,,-,i\nafter: div,,em,y,i div,emz,,y,i\nwith: div,wtt,x,u,-\none: div,kbd,tt,w,-\nchild: div,,kbd,w,- div,kbd,y,-,em\nremove: div,,em,kbd,z\nall: p,12,qs,-,-\nnone: p,,12,-,-\nnothing: \nfragment: p,ab,,-,-\n0\n<kbd></kbd>z<i>1</i><b>2</b><u>3</u>w\n<a></a><b></b>");
            }

            #[test]
            fn images_tell_of_their_loads() {
                let document = load("<img id=a onload=\"log.push('a')\"><img id=b src='data:image/png,no' onerror=\"log.push('b ' + this.complete + this.naturalWidth)\"><img id=c src='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=='><div id=into></div><script>
                    window.log = []; const $ = (id) => document.getElementById(id);
                    $('a').src = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=='; $('c').addEventListener('load', () => log.push('c'));
                    const made = new Image(); made.onload = () => log.push('made ' + made.naturalWidth); made.setAttribute('src', 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==');
                    $('into').innerHTML = '<img src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==\" onload=\"log.push(1)\">'; document.createElement('p').innerHTML = '<img src=x: onerror=\"log.push(2)\">';
                    onload = () => log.push('window');
                </script>");
                settle(&document);
                assert_eq!(eval(&document, "log.splice(0).sort().join()"), "1,2,a,b true0,c,made 1,window");
                eval(&document, "document.getElementById('c').src = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAAAAADRSSBWAAAAC0lEQVR4nGNgYAAAAAMAAbitOmMAAAAASUVORK5CYII='");
                settle(&document);
                assert_eq!(eval(&document, "log.join() + document.getElementById('c').naturalWidth"), "c2");
            }

            #[test]
            fn details_and_idle_callbacks_work_as_scripts_expect() {
                let document = load("<details id=one name=g open><summary>1</summary></details><details id=two name=g><summary id=s>2</summary></details><script>
                    window.log = []; const $ = (id) => document.getElementById(id);
                    for (const el of [$('one'), $('two')]) el.addEventListener('toggle', (e) => log.push(el.id + ' ' + e.oldState + e.newState));
                    $('two').open = true; log.push($('one').open);
                    requestIdleCallback((d) => log.push('idle ' + d.didTimeout + (d.timeRemaining() > 0))); cancelIdleCallback(requestIdleCallback(() => log.push('never')));
                    setTimeout(() => log.push('timer'), 0);
                </script>");
                settle(&document);
                assert_eq!(eval(&document, "log.splice(0).join()"), "false,two closedopen,one closedclosed,timer,idle falsetrue");
                eval(&document, "document.getElementById('one').open = true");
                settle(&document);
                assert_eq!(eval(&document, "log.join() + document.getElementById('two').open"), "one closedopen,two openclosedfalse");
            }

            #[test]
            fn documents_share_storage_and_hear_what_others_change() {
                let storage = Arc::new(WebStorage::in_memory());
                let open = |url: &str, session: &Arc<WebStorage>, source: &str| {
                    let engine = $engine.with_web_storage(Arc::clone(&storage)).with_session_storage(Arc::clone(session));
                    let document = engine.load(source, Some(url), PagePolicy::default()).unwrap();
                    settle(&document);
                    document
                };
                let listens = "<script>window.log = []; onstorage = (e) => log.push([e.key, e.oldValue, e.newValue, e.url, e.storageArea === localStorage].join());</script>";
                let (one, two) = (Arc::new(WebStorage::in_memory()), Arc::new(WebStorage::in_memory()));
                let first = open("https://a.test/1", &one, listens);
                let second = open("https://a.test/2", &two, listens);
                let other = open("https://b.test/", &two, listens);
                eval(&first, "localStorage.k = 1; localStorage.setItem('k', '2'); localStorage.setItem('k', '2'); sessionStorage.s = 'one'; localStorage.clear(); localStorage.k = 3");
                assert_eq!(second.next_wake().unwrap(), Some(second.time().unwrap()));
                for document in [&first, &second, &other] {
                    document.tick(Duration::from_secs(1)).unwrap();
                }
                assert_eq!(eval(&second, "log.join(' ')"), "k,,1,https://a.test/1,true k,1,2,https://a.test/1,true ,,,https://a.test/1,true k,,3,https://a.test/1,true");
                assert_eq!(eval(&first, "log.length"), "0");
                assert_eq!(eval(&other, "log.length + ':' + localStorage.length + ':' + localStorage.getItem('k')"), "0:0:null");
                assert_eq!(eval(&second, "[localStorage.k, localStorage.length, localStorage.key(0), localStorage.key(1), sessionStorage.length].join()"), "3,1,k,,0");
                // The next document of the tab has its session, too.
                let next = open("https://a.test/3", &one, "");
                assert_eq!(eval(&next, "[sessionStorage.s, Object.keys(localStorage), 'k' in localStorage].join()"), "one,k,true");
                // A frame that is like no other origin has none.
                // (`QuickJS` has no frames.)
                if cfg!(feature = "bmux_js") {
                let framed = open("https://a.test/4", &one, "<iframe sandbox='allow-scripts' srcdoc=\"<script>let seen; try { localStorage; seen = 'has'; } catch (e) { seen = e.name; } parent.postMessage(seen, '*')</script>\"></iframe><iframe srcdoc='<script>parent.postMessage(localStorage.k, \"*\")</script>'></iframe><script>window.log = []; onmessage = (e) => log.push(e.data);</script>");
                settle(&framed);
                assert_eq!(eval(&framed, "log.sort().join()"), "3,SecurityError");
                }
            }

            #[test]
            fn urls_follow_the_whatwg_standard() {
                let document = load("<body></body>");
                assert_eq!(
                    eval(&document, "const u = new URL('../a/./b/../c?x=1 2#f', 'https://user:pw@EXAMPLE.org:443/p/q'); [u.href, u.host, u.username, u.origin].join(' ')"),
                    "https://user:pw@example.org/a/c?x=1%202#f example.org user https://example.org"
                );
                assert_eq!(eval(&document, "new URL('http://B\u{fc}cher.de/').hostname"), "xn--bcher-kva.de");
                assert_eq!(eval(&document, "[URL.canParse('nope'), URL.canParse('/x', 'https://a.test'), URL.parse('::') === null].join()"), "false,true,true");
                assert_eq!(
                    eval(&document, "const v = new URL('https://a.test/?b=2&a=1&a=3'); v.searchParams.sort(); v.searchParams.append('c', 'x y'); [v.search, v.searchParams.getAll('a')].join(' ')"),
                    "?a=1&a=3&b=2&c=x+y 1,3"
                );
                assert_eq!(
                    eval(&document, "const w = new URL('https://a.test/p'); const sp = w.searchParams; w.search = '?k=v'; [sp.get('k'), sp === w.searchParams, String(new URLSearchParams({ a: 'é&' }))].join(' ')"),
                    "v true a=%C3%A9%26"
                );
                assert_eq!(
                    eval(&document, "const x = new URL('https://a.test:8080/'); x.port = '443'; x.protocol = 'http'; x.hash = 'h'; x.href"),
                    "http://a.test/#h"
                );
                assert_eq!(eval(&document, "try { new URL('relative') } catch (e) { e.name }"), "TypeError");
            }

            #[test]
            fn encoding_cloning_and_message_channels_work() {
                let document = load("<body></body>");
                assert_eq!(
                    eval(&document, "Array.from(new TextEncoder().encode('é😀\\ud800')).join(',')"),
                    "195,169,240,159,152,128,239,191,189"
                );
                assert_eq!(
                    eval(&document, "new TextDecoder().decode(new Uint8Array([0xef,0xbb,0xbf,104,0xc3,0xa9,0xff,0xf0,0x9f,0x98,0x80]))"),
                    "hé\u{fffd}😀"
                );
                assert_eq!(
                    eval(&document, "try { new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xc3])) } catch (e) { e.name }"),
                    "TypeError"
                );
                assert_eq!(eval(&document, "new TextDecoder('latin1').decode(new Uint8Array([0x80, 0xe9]))"), "€é");
                assert_eq!(
                    eval(&document, "const r = new TextEncoder().encodeInto('aé', new Uint8Array(2)); r.read + ':' + r.written"),
                    "1:1"
                );
                assert_eq!(
                    eval(&document, "const src = { d: new Date(0), m: new Map([[1, { deep: true }]]), s: new Set([2]) }; src.self = src; const c = structuredClone(src); [c !== src, c.self === c, c.m.get(1).deep, c.s.has(2), c.d.getTime()].join()"),
                    "true,true,true,true,0"
                );
                assert_eq!(eval(&document, "try { structuredClone(() => 1) } catch (e) { e.name }"), "DataCloneError");
                // Private elements are not own properties: a clone has only the public ones.
                assert_eq!(
                    eval(&document, "(() => { class K { #p = 1; q = 2; static has(o) { return #p in o; } } const k = new K(); const c = structuredClone(k); return [Object.keys(c).join(), c.q, K.has(c), K.has(k)].join(); })()"),
                    "q,2,false,true"
                );
                eval(&document, "window.got = []; const ch = new MessageChannel(); ch.port1.onmessage = (e) => got.push(e.data.n); ch.port2.postMessage({ n: 5 }); addEventListener('message', (e) => got.push('win:' + e.data)); postMessage('w', '*');");
                assert_eq!(eval(&document, "got.length"), "0");
                settle(&document);
                assert_eq!(eval(&document, "got.join(',')"), "5,win:w");
            }

            #[test]
            fn custom_elements_upgrade_and_get_lifecycle_callbacks() {
                let document = load(
                    r#"<body><x-greeting id="early" name="early"></x-greeting><script>
                        window.calls = [];
                        class Greeting extends HTMLElement {
                          static get observedAttributes() { return ['name']; }
                          constructor() { super(); this.made = true; }
                          connectedCallback() { calls.push('connected:' + this.getAttribute('name')); this.textContent = 'Hello ' + this.getAttribute('name'); }
                          disconnectedCallback() { calls.push('disconnected:' + this.getAttribute('name')); }
                          attributeChangedCallback(n, o, v) { calls.push('attr:' + n + ':' + o + '>' + v); }
                          get greeting() { return this.textContent; }
                        }
                        customElements.whenDefined('x-greeting').then((c) => calls.push('defined:' + (c === Greeting)));
                        customElements.define('x-greeting', Greeting);
                        const late = document.createElement('x-greeting');
                        late.setAttribute('name', 'late');
                        document.body.appendChild(late);
                        late.setAttribute('ignored', '1');
                        late.setAttribute('name', 'later');
                        late.remove();
                        window.checks = [
                          document.getElementById('early') instanceof Greeting,
                          document.getElementById('early').made,
                          late instanceof Greeting,
                          customElements.get('x-greeting') === Greeting,
                          customElements.getName(Greeting),
                          new Greeting().localName,
                          (() => { try { customElements.define('nodash', class extends HTMLElement {}); } catch (e) { return e.name; } })(),
                          (() => { try { customElements.define('x-greeting', class extends HTMLElement {}); } catch (e) { return e.name; } })(),
                        ].join(',');
                    </script></body>"#,
                );
                let snapshot = document.layout(Viewport::new(40, 10));
                assert_eq!(
                    eval(&document, "calls.join(' ')"),
                    "attr:name:null>early connected:early attr:name:null>late connected:late \
                     attr:name:late>later disconnected:later defined:true"
                );
                assert_eq!(
                    eval(&document, "checks"),
                    "true,true,true,true,x-greeting,x-greeting,SyntaxError,NotSupportedError"
                );
                let text: String = snapshot.runs.iter().map(|run| run.text.as_str()).collect();
                assert!(text.contains("Hello early"), "{text}");
            }

            #[test]
            fn fetch_xhr_and_abort_controllers_follow_the_policy() {
                let document = load(
                    r#"<body><script>
                        window.out = [];
                        fetch('data.json').then((r) => { out.push('status:' + r.status + ':' + r.ok + ':' + r.headers.get('Content-Type')); return r.json(); }).then((d) => out.push('items:' + d.items.length));
                        const ac = new AbortController();
                        fetch('data.json', { signal: ac.signal }).then(() => out.push('not aborted'), (e) => out.push('abort:' + e.name));
                        ac.abort();
                        fetch(new Request('data.json', { method: 'POST', body: 'x' })).catch((e) => out.push('post:' + e.name));
                        fetch('missing.json').catch((e) => out.push('missing:' + e.name));
                        const xhr = new XMLHttpRequest();
                        const states = [];
                        xhr.onreadystatechange = () => states.push(xhr.readyState);
                        xhr.open('GET', 'data.json');
                        xhr.responseType = 'json';
                        xhr.onload = () => out.push('xhr:' + xhr.status + ':' + xhr.response.items.join('') + ':' + states.join(''));
                        xhr.send();
                        const aborted = new XMLHttpRequest();
                        aborted.open('GET', 'data.json');
                        aborted.onabort = () => out.push('xhr-abort');
                        aborted.onload = () => out.push('xhr-abort-loaded');
                        aborted.send();
                        aborted.abort();
                        const h = new Headers([['X-A', '1']]);
                        h.append('x-a', '2');
                        out.push('headers:' + h.get('x-a') + ':' + [...h.keys()].join());
                        Response.json({ ok: 1 }).json().then((v) => out.push('json:' + v.ok));
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                settle(&document);
                let mut out: Vec<String> = eval(&document, "out.join('|')").split('|').map(String::from).collect();
                out.sort();
                assert_eq!(
                    out,
                    [
                        "abort:AbortError",
                        "headers:1, 2:x-a",
                        "items:3",
                        "json:1",
                        "missing:TypeError",
                        "post:TypeError",
                        "status:200:true:application/json",
                        "xhr-abort",
                        "xhr:200:123:1234",
                    ]
                );
            }


            /// SVG text is measured in the face the renderer selects: families from
            /// attributes, inline styles and the SVG's own style rules, and canvas text in
            /// the same page fonts.
            #[cfg(feature = "canvas")]
            #[test]
            fn svg_and_canvas_text_measure_in_the_page_fonts() {
                let document = load(
                    r#"<body><svg width="200" height="60"><style>.ruled { font-family: monospace; font-size: 16px }</style>
                    <text id="attr" font-family="monospace" font-size="16" y="20">iiiiWWWW</text>
                    <text id="ruled" class="ruled" y="40">iiiiWWWW</text>
                    <text id="inline" style="font-family: monospace; font-size: 16px" y="60">iiiiWWWW</text>
                    <text id="serif" font-size="16" y="60">iiiiWWWW</text>
                    </svg><canvas id="c"></canvas>
                    <script>
                        const len = (id) => document.getElementById(id).getComputedTextLength();
                        const ctx = document.getElementById('c').getContext('2d');
                        ctx.font = '16px monospace';
                        window.report = [
                            Math.abs(len('attr') - len('ruled')) < 0.01,
                            Math.abs(len('attr') - len('inline')) < 0.01,
                            Math.abs(len('attr') - ctx.measureText('iiiiWWWW').width) < 0.5,
                            len('serif') > 0,
                        ].join(',');
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(eval(&document, "report"), "true,true,true,true");
            }

            /// Patterns, path objects, hit tests and encoding reach `bmux_canvas`.
            #[cfg(feature = "canvas")]
            #[test]
            fn canvas_patterns_paths_hit_tests_and_encoding() {
                let document = load(
                    r#"<body><canvas id="c" width="20" height="10"></canvas><canvas id="tile" width="2" height="2"></canvas>
                    <script>
                        const out = [];
                        const ctx = document.getElementById('c').getContext('2d');
                        const px = (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data).join(' ');
                        // A two-by-two tile: red on the left column, blue on the right.
                        const tile = document.getElementById('tile').getContext('2d');
                        tile.fillStyle = 'red'; tile.fillRect(0, 0, 1, 2);
                        tile.fillStyle = 'blue'; tile.fillRect(1, 0, 1, 2);
                        const pattern = ctx.createPattern(tile.canvas, 'repeat');
                        out.push('pattern:' + (pattern instanceof CanvasPattern));
                        ctx.fillStyle = pattern;
                        ctx.fillRect(0, 0, 4, 2);
                        out.push('tiles:' + px(0, 0) + '|' + px(1, 0) + '|' + px(2, 1));
                        // A pattern matrix shifts the tiles one pixel.
                        pattern.setTransform(new DOMMatrix([1, 0, 0, 1, 1, 0]));
                        ctx.fillStyle = pattern;
                        ctx.fillRect(0, 2, 4, 2);
                        out.push('shifted:' + px(0, 2) + '|' + px(1, 2));
                        try { ctx.createPattern(tile.canvas, 'diagonal'); } catch (e) { out.push('bad:' + e.name); }
                        // Path objects: from SVG data, copied, added with a matrix.
                        const square = new Path2D('M 10 0 h 4 v 4 h -4 Z');
                        const copy = new Path2D(square);
                        const both = new Path2D();
                        both.addPath(copy);
                        both.addPath(square, new DOMMatrix([1, 0, 0, 1, 5, 5]));
                        out.push('in:' + [ctx.isPointInPath(both, 12, 2), ctx.isPointInPath(both, 17, 7), ctx.isPointInPath(both, 17, 2)].join(','));
                        const ring = new Path2D();
                        ring.rect(0, 0, 10, 10); ring.rect(2, 2, 6, 6);
                        out.push('rule:' + ctx.isPointInPath(ring, 5, 5) + ',' + ctx.isPointInPath(ring, 5, 5, 'evenodd'));
                        ctx.lineWidth = 2;
                        out.push('stroke:' + ctx.isPointInStroke(square, 10, 2) + ',' + ctx.isPointInStroke(square, 12, 2));
                        // The current default path survives filling a path object.
                        ctx.beginPath(); ctx.rect(0, 6, 2, 2);
                        ctx.fillStyle = 'lime'; ctx.fill(both);
                        out.push('current:' + ctx.isPointInPath(1, 7) + ',' + ctx.isPointInPath(12, 2));
                        out.push('filled:' + px(12, 2));
                        ctx.fill();
                        out.push('default:' + px(1, 7));
                        // isPointInPath follows the transform the path is drawn with.
                        ctx.translate(100, 0);
                        out.push('moved:' + ctx.isPointInPath(square, 112, 2) + ',' + ctx.isPointInPath(square, 12, 2));
                        ctx.resetTransform();
                        try { new Path2D().arc(0, 0, -1, 0, 1); } catch (e) { out.push('arc:' + e.name); }
                        // toDataURL is a PNG of the bitmap; toBlob hands the same bytes over.
                        const url = ctx.canvas.toDataURL();
                        out.push('url:' + url.slice(0, 22) + ':' + (url.length > 40));
                        out.push('empty:' + document.createElement('canvas').toDataURL().slice(0, 22));
                        const zero = document.createElement('canvas'); zero.width = 0;
                        out.push('zero:' + zero.toDataURL());
                        window.blob = 'pending';
                        ctx.canvas.toBlob((b) => {
                            b.arrayBuffer().then((buf) => {
                                const bytes = new Uint8Array(buf);
                                window.blob = b.type + ':' + (b.size > 40) + ':' + (b.size === atob(url.slice(22)).length) + ':' + bytes[1] + bytes[2] + bytes[3];
                            });
                        });
                        window.out = out;
                    </script></body>"#,
                );
                let _ = document.layout(Viewport::new(40, 10));
                settle(&document);
                assert_eq!(
                    eval(&document, "out.join('\\n')"),
                    [
                        "pattern:true",
                        "tiles:255 0 0 255|0 0 255 255|255 0 0 255",
                        "shifted:0 0 255 255|255 0 0 255",
                        "bad:SyntaxError",
                        "in:true,true,false",
                        "rule:true,false",
                        "stroke:true,false",
                        "current:true,false",
                        "filled:0 255 0 255",
                        "default:0 255 0 255",
                        "moved:true,false",
                        "arc:IndexSizeError",
                        "url:data:image/png;base64,:true",
                        "empty:data:image/png;base64,",
                        "zero:data:,",
                    ]
                    .join("\n")
                );
                assert_eq!(eval(&document, "blob"), "image/png:true:true:807871");
            }
        }
    };
}

#[cfg(feature = "simulator")]
web_platform_suite!(simulator, HtmlEngine::simulator());

#[cfg(feature = "native")]
web_platform_suite!(native, HtmlEngine::native());

/// (The simulator has no shadow trees, and knows nothing of `<picture>`.)
#[cfg(feature = "native")]
#[test]
fn slots_are_assigned_by_hand_and_pictures_choose() {
    let source = "<div id=host><b id=b>b</b><i id=i>i</i></div><picture><source type=image/avif srcset='data:image/avif,x'><source srcset='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg== 2x'><img id=e src='data:image/png,no'></picture><script>
        window.log = []; const $ = (id) => document.getElementById(id);
        const root = $('host').attachShadow({ mode: 'open', slotAssignment: 'manual' }); root.innerHTML = '<slot></slot>'; const slot = root.firstChild;
        log.push(root.slotAssignment + slot.assignedNodes().length); slot.assign($('i'), $('b')); log.push(slot.assignedNodes().map((n) => n.id).join(''), $('b').assignedSlot === slot); slot.assign(); log.push(slot.assignedNodes().length);
        $('e').onload = () => log.push('e ' + ($('e').currentSrc === 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=='));
        </script>";
    let document = (HtmlEngine::native())
        .load(source, Some("https://a.test/"), PagePolicy::default())
        .unwrap();
    settle(&document);
    assert_eq!(eval(&document, "log.join()"), "manual0,ib,true,0,e true");
}
