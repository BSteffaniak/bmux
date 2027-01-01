//! Page scripts, run against every enabled DOM backend through the same
//! bindings: events and default actions, forms and the host bridge, timers,
//! observers, storage, network policy, resource bounds, and garbage
//! collection of detached nodes.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmux_html::models::{
    Activation, CellPoint, ColorScheme, ConsoleLevel, ConsoleMessage, InputEvent, LayoutSnapshot,
    Modifiers, NetworkPolicy, PagePolicy, ResourceLimits, ScriptPolicy, TextRunKind, Viewport,
};
use bmux_html::{AssetRequest, BridgeConfig, ConsoleSink, HostBridge, HtmlEngine, StorageHook};

/// The painted text, one line per row.
fn text(snapshot: &LayoutSnapshot) -> String {
    let mut rows: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
    for run in &snapshot.runs {
        for cluster in &run.clusters {
            rows.entry(run.origin.row).or_default().insert(
                run.origin.col + cluster.offset,
                run.cluster_text(cluster).to_string(),
            );
        }
    }
    rows.into_values()
        .map(|row| {
            let mut line = String::new();
            let mut col = 0;
            for (at, text) in row {
                while col < at {
                    line.push(' ');
                    col += 1;
                }
                col += u32::try_from(bmux_cell_geometry::display_width(&text)).unwrap_or(1);
                line.push_str(&text);
            }
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first cell of the element with `id` in the latest layout.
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

fn node_of(document: &bmux_html::Document, id: &str) -> bmux_html::models::NodeId {
    let id = id.to_string();
    document
        .with_page(move |hosted| hosted.page.borrow().element_by_id(&id).expect("element"))
        .unwrap()
}

/// `script` with a `return` before its last statement.
fn returning(script: &str) -> String {
    let at = script.rfind("; ").map_or(0, |at| at + 2);
    format!("{}return {}", &script[..at], &script[at..])
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

fn key(document: &bmux_html::Document, key: &str) -> bmux_html::models::DispatchOutcome {
    document
        .dispatch(InputEvent::Key {
            key: key.to_string(),
            modifiers: Modifiers::default(),
        })
        .unwrap()
}

#[derive(Default)]
struct Log(Mutex<Vec<ConsoleMessage>>);

impl ConsoleSink for Log {
    fn message(&self, _base: &str, message: &ConsoleMessage) {
        self.0.lock().unwrap().push(message.clone());
    }
}

#[derive(Default)]
struct Store(Mutex<BTreeMap<String, BTreeMap<String, String>>>);

impl StorageHook for Store {
    fn load(&self, base: &str) -> BTreeMap<String, String> {
        self.0
            .lock()
            .unwrap()
            .get(base)
            .cloned()
            .unwrap_or_default()
    }

    fn store(&self, base: &str, entries: &BTreeMap<String, String>) {
        self.0
            .lock()
            .unwrap()
            .insert(base.to_string(), entries.clone());
    }
}

struct Echo;

impl HostBridge for Echo {
    fn call(&self, _global: &str, method: &str, payload: &str) -> Option<String> {
        (method == "ask").then(|| format!("{{\"echo\":{payload}}}"))
    }
}

const COUNTER: &str = r#"<!doctype html><html><body>
<p id="count">Count: 0</p>
<button id="inc">Add one</button>
<a id="link" href="next.html">next</a>
<script>
  let count = 0;
  const phases = [];
  document.getElementById('inc').addEventListener('click', (e) => {
    count += 1;
    document.getElementById('count').textContent = 'Count: ' + count;
    phases.push('target:' + e.eventPhase);
  });
  document.body.addEventListener('click', (e) => phases.push('bubble:' + e.eventPhase));
  document.addEventListener('click', (e) => phases.push('capture:' + e.eventPhase), true);
  document.getElementById('link').addEventListener('click', (e) => e.preventDefault());
  window.phases = phases;
</script>
</body></html>"#;

const FORM: &str = r#"<!doctype html><html><body>
<form id="ask" action="/answer" method="post">
  <input id="name" name="name" placeholder="Your name">
  <label><input id="agree" type="checkbox" name="agree"> agree</label>
  <select id="color" name="color"><option>red</option><option value="g">green</option></select>
  <button id="send">Send</button>
</form>
<form id="plain" action="done.html"><input name="q" value="term"><button id="go">Go</button></form>
<p id="log"></p>
<script>
  const ask = document.getElementById('ask');
  window.changes = [];
  document.getElementById('agree').addEventListener('change', (e) => changes.push('agree:' + e.target.checked));
  document.getElementById('color').addEventListener('change', (e) => changes.push('color:' + e.target.value));
  document.getElementById('name').addEventListener('input', (e) => { document.getElementById('log').textContent = 'typed ' + e.target.value; });
  ask.addEventListener('submit', (e) => {
    e.preventDefault();
    const data = { name: ask.elements.name.value, agree: document.getElementById('agree').checked, color: document.getElementById('color').value };
    window.reply = host.ask(data);
    host.send(data);
  });
</script>
</body></html>"#;

macro_rules! script_suite {
    // `$pixels`: whether scripts see browser geometry in CSS px (native) rather than the
    // painted cell grid (simulator).
    ($name:ident, $engine:expr, $pixels:expr) => {
        mod $name {
            use super::*;

            const PIXEL_GEOMETRY: bool = $pixels;

            fn engine() -> HtmlEngine {
                $engine
            }

            fn load(source: &str) -> bmux_html::Document {
                engine()
                    .load(source, Some("https://pages.local/guide/"), PagePolicy::default())
                    .expect("load")
            }

            #[test]
            fn clicks_reach_listeners_through_capture_target_and_bubble() {
                let document = load(COUNTER);
                let _ = document.layout(Viewport::new(60, 20));
                let button = cell_of(&document, "inc");
                for _ in 0..2 {
                    let outcome = document.dispatch(InputEvent::Click { point: button }).unwrap();
                    assert!(outcome.dirty.layout, "{outcome:?}");
                }
                let snapshot = document.layout(Viewport::new(60, 20));
                assert!(text(&snapshot).contains("Count: 2"), "{}", text(&snapshot));
                assert_eq!(
                    eval(&document, "phases.slice(0, 3).join(',')"),
                    "capture:1,target:2,bubble:3"
                );
                // A cancelled link click activates nothing.
                let link = cell_of(&document, "link");
                let outcome = document.dispatch(InputEvent::Click { point: link }).unwrap();
                assert!(outcome.activations.is_empty(), "{outcome:?}");
                // Keyboard activation of the focused button clicks it.
                let inc = node_of(&document, "inc");
                document.dispatch(InputEvent::Focus { node: Some(inc) }).unwrap();
                key(&document, "Enter");
                assert_eq!(eval(&document, "count"), "3");
                assert_eq!(eval(&document, "document.activeElement.id"), "inc");
            }

            #[test]
            fn forms_take_typed_input_and_submit_through_the_host_bridge() {
                let document = engine()
                    .with_bridge(BridgeConfig::new("host", ["send", "ask"]).with_handler(Arc::new(Echo)))
                    .load(FORM, Some("https://pages.local/guide/"), PagePolicy::default())
                    .unwrap();
                let snapshot = document.layout(Viewport::new(60, 30));
                let controls: Vec<&str> = snapshot
                    .runs
                    .iter()
                    .filter(|run| run.kind == TextRunKind::Control)
                    .map(|run| run.text.as_str())
                    .collect();
                assert!(controls.contains(&"Your name"), "{controls:?}");
                assert!(controls.contains(&"[ ]"), "{controls:?}");
                assert!(controls.iter().any(|c| c.starts_with("red")), "{controls:?}");

                let name = node_of(&document, "name");
                document.dispatch(InputEvent::Focus { node: Some(name) }).unwrap();
                for ch in ["A", "d", "x"] {
                    key(&document, ch);
                }
                key(&document, "Backspace");
                document
                    .dispatch(InputEvent::Text { text: "a".into() })
                    .unwrap();
                assert_eq!(eval(&document, "document.getElementById('name').value"), "Ada");
                let snapshot = document.layout(Viewport::new(60, 30));
                assert!(text(&snapshot).contains("typed Ada"), "{}", text(&snapshot));

                // Clicking the label's text toggles its checkbox.
                document.dispatch(InputEvent::Click { point: cell_of(&document, "agree") }).unwrap();
                let color = node_of(&document, "color");
                document.dispatch(InputEvent::Focus { node: Some(color) }).unwrap();
                key(&document, "ArrowDown");
                assert_eq!(eval(&document, "changes.join(',')"), "agree:true,color:g");
                let snapshot = document.layout(Viewport::new(60, 30));
                assert!(
                    snapshot.runs.iter().any(|run| run.kind == TextRunKind::Control && run.text == "[x]"),
                    "{:?}",
                    snapshot.runs.iter().map(|r| &r.text).collect::<Vec<_>>()
                );

                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "send") })
                    .unwrap();
                assert_eq!(
                    outcome.activations,
                    vec![Activation::HostMessage {
                        bridge: "host".into(),
                        method: "ask".into(),
                        payload: r#"{"name":"Ada","agree":true,"color":"g"}"#.into(),
                    }, Activation::HostMessage {
                        bridge: "host".into(),
                        method: "send".into(),
                        payload: r#"{"name":"Ada","agree":true,"color":"g"}"#.into(),
                    }],
                );
                assert_eq!(eval(&document, "reply.echo.name"), "Ada");

                // A form no script stops submits to the host.
                let outcome = document
                    .dispatch(InputEvent::Click { point: cell_of(&document, "go") })
                    .unwrap();
                assert_eq!(
                    outcome.activations,
                    vec![Activation::Submit {
                        form: node_of(&document, "plain"),
                        action: Some("https://pages.local/guide/done.html".into()),
                        method: "get".into(),
                        fields: vec![("q".into(), "term".into())],
                    }]
                );
            }

            #[test]
            fn timers_and_animation_frames_run_on_ticks() {
                let document = load(r#"<body><p id="t">waiting</p><script>
                    window.frames_seen = 0;
                    setTimeout(() => document.getElementById('t').textContent = 'timeout ran', 50);
                    const id = setInterval(() => { window.ticks = (window.ticks || 0) + 1; if (ticks === 3) clearInterval(id); }, 10);
                    function frame(t) { frames_seen++; if (frames_seen < 5) requestAnimationFrame(frame); }
                    requestAnimationFrame(frame);
                </script></body>"#);
                assert_eq!(document.next_wake().unwrap(), Some(Duration::ZERO));
                for ms in [16u64, 32, 48, 64, 80, 96] {
                    document.tick(Duration::from_millis(ms)).unwrap();
                }
                assert_eq!(eval(&document, "frames_seen"), "5");
                assert_eq!(eval(&document, "ticks"), "3");
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(text(&snapshot).contains("timeout ran"));
                assert_eq!(document.next_wake().unwrap(), None);
                assert_eq!(eval(&document, "performance.now()"), "96");
            }

            /// A page draws between two tasks, so a frame does not wait for all those that are due.
            #[test]
            fn frames_that_wait_run_before_the_tasks() {
                let document = load(r#"<body><script>
                    window.out = [];
                    const channel = new MessageChannel();
                    channel.port1.onmessage = () => {
                        out.push('task');
                        requestAnimationFrame(() => out.push('second frame'));
                    };
                    channel.port2.postMessage(0);
                    requestAnimationFrame(() => out.push('frame'));
                </script></body>"#);
                document.tick(Duration::from_millis(10)).unwrap();
                assert_eq!(eval(&document, "out.join()"), "frame,task");
                // The next one is due when the screen could show it.
                assert_eq!(document.next_wake().unwrap(), Some(Duration::from_millis(26)));
                document.tick(Duration::from_millis(26)).unwrap();
                assert_eq!(eval(&document, "out.join()"), "frame,task,second frame");
                assert_eq!(document.next_wake().unwrap(), None);
                // One that a task asks for is not put off when no other was before it.
                document.evaluate("channel.port2.postMessage(0); 0").unwrap();
                document.tick(Duration::from_millis(50)).unwrap();
                assert_eq!(
                    eval(&document, "out.join()"),
                    "frame,task,second frame,task,second frame"
                );
            }

            #[test]
            fn an_interval_is_set_again_after_its_callback() {
                let document = load(r#"<body><script>
                    window.log = [];
                    const id = setInterval(() => {
                        log.push('interval');
                        if (log.length > 4) clearInterval(id);
                        else setTimeout(() => log.push('timeout'), 10);
                    }, 10);
                </script></body>"#);
                for ms in [10u64, 20, 30, 40] {
                    document.tick(Duration::from_millis(ms)).unwrap();
                }
                assert_eq!(eval(&document, "log.join()"), "interval,timeout,interval,timeout,interval");
                assert_eq!(document.next_wake().unwrap(), None);
            }

            #[test]
            fn timers_that_set_one_another_wait_for_4_ms_from_the_seventh_on() {
                let document = load(r#"<body><script>
                    window.timeouts = []; window.intervals = []; window.messages = [];
                    const now = () => performance.now();
                    (function chain() { if (timeouts.push(now()) < 10) setTimeout(chain, 0); })();
                    const id = setInterval(() => { if (intervals.push(now()) === 8) clearInterval(id); }, 1);
                    // Messages are no timers, so programs use them to go on at once.
                    const { port1, port2 } = new MessageChannel();
                    port1.onmessage = () => { if (messages.push(now()) < 10) port2.postMessage(0); };
                    port2.postMessage(0);
                </script></body>"#);
                for _ in 0..50 {
                    let Some(next) = document.next_wake().unwrap() else { break };
                    document.tick(next).unwrap();
                }
                assert_eq!(document.next_wake().unwrap(), None);
                assert_eq!(eval(&document, "timeouts.join()"), "0,0,0,0,0,0,0,4,8,12");
                assert_eq!(eval(&document, "intervals.join()"), "1,2,3,4,5,6,10,14");
                assert_eq!(eval(&document, "messages.join()"), "0,0,0,0,0,0,0,0,0,0");
            }

            #[test]
            fn many_timers_run_in_order_and_those_cleared_do_not() {
                let document = load(r#"<body><script>
                    window.ran = [];
                    window.wrong = [];
                    const set = [];
                    // (Numbers that look mixed, and are the same each time.)
                    let mixed = 1;
                    const next = (below) => (mixed = mixed * 48271 % 2147483647) % below;
                    for (let i = 0; i < 3000; i += 1) {
                        const at = next(200), one = { at, i, cleared: false };
                        one.id = setTimeout(() => {
                            if (one.cleared) wrong.push(i);
                            ran.push(one);
                            one.ran = true;
                            // One that may have run, be due now, or be due later.
                            const other = set[next(set.length)];
                            if (!other.ran) other.cleared = true;
                            clearTimeout(other.id);
                        }, at);
                        set.push(one);
                    }
                    for (let i = 0; i < 3000; i += 3) { clearTimeout(set[i].id); set[i].cleared = true; }
                    const ends = () => {
                        for (let i = 1; i < ran.length; i += 1) {
                            const a = ran[i - 1], b = ran[i];
                            if (a.at > b.at || (a.at === b.at && a.i > b.i)) wrong.push(i);
                        }
                        const missed = set.filter((one) => !one.cleared && !one.ran).length;
                        return [wrong.length, missed, ran.length > 1000, new Set(ran).size === ran.length].join();
                    };
                </script></body>"#);
                while let Some(next) = document.next_wake().unwrap() {
                    document.tick(next + Duration::from_millis(7)).unwrap();
                }
                assert_eq!(eval(&document, "ends()"), "0,0,true,true");
            }

            #[test]
            fn event_handlers_take_their_place_among_the_listeners() {
                let document = load(r#"<body><script>
                    const ran = [];
                    const say = (what) => () => { ran.push(what); };
                    const tell = (target, type) => {
                        ran.length = 0;
                        target.dispatchEvent(new Event(type));
                        return ran.join('');
                    };
                    window.order = (target, type) => {
                        const on = 'on' + type, told = [target[on]];
                        target.addEventListener(type, say('1'));
                        const first = target[on] = say('a');
                        target.addEventListener(type, say('2'));
                        told.push(tell(target, type), target[on] === first);
                        // Another one, in the same place.
                        target[on] = say('b');
                        told.push(tell(target, type));
                        // None, and then one in a new place. What is no object is none, too.
                        target[on] = null;
                        told.push(tell(target, type), target[on]);
                        target[on] = say('c');
                        told.push(tell(target, type));
                        target[on] = 5;
                        told.push(tell(target, type), target[on]);
                        return told.join() + (Object.hasOwn(target, on) || !(on in target) ? ' own' : '');
                    };
                    const request = new XMLHttpRequest();
                    window.targets = [
                        [new WebSocket('wss://a.test'), 'open message error close'],
                        [new EventSource('https://a.test'), 'open message error'],
                        [request, 'readystatechange loadstart progress abort error load timeout loadend'],
                        [request.upload, 'loadstart progress abort error load timeout loadend'],
                        [new FileReader(), 'loadstart progress load abort error loadend'],
                        [new AbortController().signal, 'abort'],
                        [new MessageChannel().port1, 'message messageerror'],
                        [matchMedia('print'), 'change'],
                    ];
                </script></body>"#);
                let orders = "[...new Set(targets.flatMap(([target, types]) => types.split(' ').map((type) => order(target, type))))].join('|')";
                assert_eq!(eval(&document, orders), ",1a2,true,1b2,12,,12c,12,");
            }

            #[test]
            fn event_handlers_change_while_their_event_runs() {
                let document = load(r#"<body><script>
                    window.run = (script) => {
                        const { signal } = new AbortController(), log = [];
                        const event = new Event('abort', { cancelable: true });
                        script(signal, (what) => () => { log.push(what); }, log);
                        log.push(signal.dispatchEvent(event));
                        return log.join();
                    };
                </script></body>"#);
                for (script, expected) in [
                    // One that was removed does not run, also if there is a new one: that has a new place.
                    ("(s, say) => { s.addEventListener('abort', () => { s.onabort = null; }); s.onabort = say('gone'); }", "true"),
                    ("(s, say) => { s.addEventListener('abort', () => { s.onabort = null; s.onabort = say('new'); }); s.onabort = say('old'); }", "true"),
                    // One that was replaced runs as what it is now.
                    ("(s, say) => { s.addEventListener('abort', () => { s.onabort = say('new'); }); s.onabort = say('old'); }", "new,true"),
                    ("(s, say) => { s.onabort = say('handler'); s.addEventListener('abort', say('listener')); s.addEventListener('abort', () => s.onabort); }", "handler,listener,true"),
                    // `false` cancels, but only from a handler.
                    ("(s) => { s.onabort = () => false; }", "false"),
                    ("(s) => { s.addEventListener('abort', () => false); }", "true"),
                    // The function is a listener besides if it is added as one, and stays when that goes.
                    ("(s, say) => { const f = say('f'); s.onabort = f; s.addEventListener('abort', f); }", "f,f,true"),
                    ("(s, say) => { const f = say('f'); s.onabort = f; s.removeEventListener('abort', f); }", "f,true"),
                    ("(s, say) => { s.onabort = (e) => { e.stopImmediatePropagation(); }; s.addEventListener('abort', say('no')); }", "true"),
                    ("(s, say, log) => { s.onabort = function (e) { log.push(this === s, e.type); }; }", "true,abort,true"),
                    // An object keeps its place without being called, and one that throws holds nobody up.
                    ("(s, say) => { s.onabort = { handleEvent: say('no') }; s.addEventListener('abort', say('1')); s.onabort = say('0'); }", "0,1,true"),
                    ("(s, say) => { s.onabort = { handleEvent: say('no') }; }", "true"),
                    ("(s, say) => { s.onabort = () => { throw new Error('x'); }; s.addEventListener('abort', say('1')); }", "1,true"),
                ] {
                    assert_eq!(eval(&document, &format!("run({script})")), expected, "{script}");
                }
                // Properties that only look like handlers are none.
                let own = "(() => { let ran = 0; const target = new EventTarget(); target.onhello = () => { ran += 1; };
                    target.dispatchEvent(new Event('hello')); return ran; })()";
                assert_eq!(eval(&document, own), "0");
            }

            #[test]
            fn event_handlers_of_nodes_and_the_window_take_their_place() {
                let document = load(r#"<body><p id="p"></p><script>
                    const ran = [];
                    const say = (what) => () => { ran.push(what); };
                    const tell = (target, type) => {
                        ran.length = 0;
                        target.dispatchEvent(new Event(type));
                        return ran.join('');
                    };
                    window.order = (target, type) => {
                        const on = 'on' + type, told = [target[on]];
                        target.addEventListener(type, say('1'));
                        const first = target[on] = say('a');
                        target.addEventListener(type, say('2'));
                        told.push(tell(target, type), target[on] === first);
                        target[on] = say('b');
                        told.push(tell(target, type));
                        target[on] = null;
                        told.push(tell(target, type), target[on]);
                        target[on] = say('c');
                        told.push(tell(target, type));
                        // A new place also if nothing happens between the two.
                        target.addEventListener(type, say('3'));
                        target[on] = null; target[on] = say('d');
                        told.push(tell(target, type));
                        target[on] = 5;
                        told.push(tell(target, type), target[on]);
                        return told.join();
                    };
                </script></body>"#);
                for (target, types) in [
                    ("document.getElementById('p')", "click load change keydown"),
                    ("document.createElement('p')", "click load"),
                    ("document", "click scroll keydown"),
                    ("document.body", "click"),
                    ("window", "click load resize scroll message hashchange popstate unhandledrejection focus"),
                ] {
                    for kind in types.split(' ') {
                        let told = eval(&document, &format!("order({target}, '{kind}')"));
                        assert_eq!(told, ",1a2,true,1b2,12,,12c,123d,123,", "{target} {kind}");
                    }
                }
            }

            #[test]
            fn handler_attributes_take_their_place_among_the_listeners() {
                let document = load(r#"<body>
                <script>window.ran = []; window.say = (what) => () => { ran.push(what); };</script>
                <b id="parsed" onclick="ran.push('attribute')"></b><b id="plain"></b><script>
                    window.run = (id, script) => {
                        ran.length = 0;
                        const node = document.getElementById(id).cloneNode(true);
                        script(node);
                        node.dispatchEvent(new Event('click'));
                        return ran.join();
                    };
                </script></body>"#);
                for (id, script, expected) in [
                    // One that was parsed is older than all listeners.
                    ("parsed", "(n) => { n.addEventListener('click', say('1')); }", "attribute,1"),
                    ("parsed", "(n) => { n.addEventListener('click', say('1')); n.onclick = say('property'); }", "property,1"),
                    ("parsed", "(n) => { n.onclick = null; n.addEventListener('click', say('1')); n.onclick = say('property'); }", "1,property"),
                    ("parsed", "(n) => { n.onclick = null; }", ""),
                    ("parsed", "(n) => { n.addEventListener('click', say('1')); n.removeAttribute('onclick'); }", "1"),
                    // One that is set later comes after those there are, and keeps its place.
                    ("plain", "(n) => { n.addEventListener('click', say('1')); n.setAttribute('onclick', \"ran.push('set')\"); n.addEventListener('click', say('2')); }", "1,set,2"),
                    ("plain", "(n) => { n.setAttribute('onClick', \"ran.push('a')\"); n.addEventListener('click', say('1')); n.setAttribute('onclick', \"ran.push('b')\"); }", "b,1"),
                    ("plain", "(n) => { n.setAttribute('onclick', \"ran.push('a')\"); n.addEventListener('click', say('1')); n.removeAttribute('onclick'); n.setAttribute('onclick', \"ran.push('b')\"); }", "1,b"),
                    // The attribute and the property set the same handler: the last one counts.
                    ("plain", "(n) => { n.onclick = say('property'); n.setAttribute('onclick', \"ran.push('attribute')\"); }", "attribute"),
                    ("plain", "(n) => { n.onclick = say('property'); n.removeAttribute('onclick'); }", "property"),
                    ("parsed", "(n) => { n.onclick = say('property'); n.removeAttribute('onclick'); }", ""),
                    // While the event runs.
                    ("parsed", "(n) => { n.addEventListener('click', () => { n.onclick = null; }, true); }", ""),
                    ("plain", "(n) => { n.addEventListener('click', () => { n.onclick = null; n.onclick = say('new'); }); n.onclick = say('old'); }", ""),
                    ("plain", "(n) => { n.addEventListener('click', () => { n.onclick = say('new'); }); n.onclick = say('old'); }", "new"),
                ] {
                    assert_eq!(eval(&document, &format!("run('{id}', {script})")), expected, "{script}");
                }
            }

            #[test]
            fn handler_attributes_take_their_place_however_their_node_was_made() {
                let document = load(r#"<body><div id="box"></div><script>
                    window.ran = [];
                    const html = `<b id="made" onclick="ran.push('attribute')"></b>`;
                    const box = document.getElementById('box');
                    document.write(html.replace('made', 'written'));
                    window.make = {
                        innerHTML() { box.innerHTML = html; return box.firstChild; },
                        insertAdjacentHTML() { box.insertAdjacentHTML('beforeend', html); return box.lastChild; },
                        outerHTML() { box.innerHTML = '<i></i>'; box.firstChild.outerHTML = html; return box.firstChild; },
                        cloneNode() { box.innerHTML = html; return box.cloneNode(true).firstChild; },
                        importNode() { box.innerHTML = html; return document.importNode(box.firstChild, true); },
                        write() { return document.getElementById('written'); },
                    };
                    window.run = (how) => {
                        const node = make[how]();
                        node.addEventListener('click', () => ran.push('1'));
                        node.addEventListener('click', () => ran.push('capture'), true);
                        node.dispatchEvent(new Event('click'));
                        return ran.splice(0).join();
                    };
                </script></body>"#);
                for how in eval(&document, "Object.keys(make).join()").split(',') {
                    let told = eval(&document, &format!("run('{how}')"));
                    assert_eq!(told, "capture,attribute,1", "{how}");
                }
            }

            #[test]
            fn templates_hold_their_contents_apart() {
                let document = load(r#"<body><div id="box"></div>
                <template id="parsed"><i>in</i><template><b>deep</b></template></template><script>
                    window.html = '<i class="x">a</i><template><b>deep</b></template>c';
                    window.box = document.getElementById('box');
                    window.made = () => { const t = document.createElement('template'); t.innerHTML = html; return t; };
                    window.told = (t) => [t.childNodes.length, t.content.childNodes.length, t.innerHTML === html,
                        t.content.firstChild.className, t.content.querySelector('template').content.firstChild.outerHTML].join();
                    window.fails = (f) => { try { f(); return 'nothing'; } catch (e) { return e.name; } };
                </script></body>"#);
                const TOLD: &str = "0,3,true,x,<b>deep</b>";
                for (script, expected) in [
                    // Contents are a fragment of their own, always the same one.
                    ("const t = made(); told(t)", TOLD),
                    ("const t = made(); [t.content === t.content, t.content.nodeType, t.content.nodeName, t.content instanceof DocumentFragment, t.content.parentNode, t.content.isConnected].join()", "true,11,#document-fragment,true,,false"),
                    ("const t = made(); [t.content.firstChild.parentNode === t.content, t.content.firstChild.getRootNode() === t.content, t.contains(t.content.firstChild), t.content.contains(t.content.firstChild)].join()", "true,true,false,true"),
                    ("const t = made(); [t.textContent, t.content.textContent, t.querySelector('i'), t.content.querySelectorAll('b').length].join()", ",ac,,0"),
                    ("const t = document.getElementById('parsed'); [t.childNodes.length, t.innerHTML, t.content.lastChild.content.textContent, document.querySelector('b')].join()", "0,<i>in</i><template><b>deep</b></template>,deep,"),
                    // Written and read through the template.
                    ("const t = made(); t.outerHTML === '<template>' + html + '</template>'", "true"),
                    ("const t = made(); const old = t.content.firstChild; t.innerHTML = 'x'; [t.content.childNodes.length, t.innerHTML, old.parentNode].join()", "1,x,"),
                    ("const t = made(); t.content.append(document.createElement('u'), 'd'); t.innerHTML === html + '<u></u>d'", "true"),
                    ("const t = made(); t.content.textContent = 'only'; t.innerHTML", "only"),
                    ("const t = made(); t.append('child'); [t.innerHTML === html, t.childNodes.length, t.textContent].join()", "true,1,child"),
                    ("const t = document.createElement('template'); t.innerHTML = '<tr><td>1</td></tr>'; t.innerHTML", "<tr><td>1</td></tr>"),
                    // Copies have contents of their own, and only deep ones.
                    ("const t = made(), c = t.cloneNode(true); c.content.append('!'); [c.content === t.content, told(t), c.innerHTML === html + '!'].join()", "false,0,3,true,x,<b>deep</b>,true"),
                    ("told(document.importNode(made(), true))", TOLD),
                    ("made().cloneNode(false).content.childNodes.length", "0"),
                    ("const c = made().content.cloneNode(true); [c.nodeType, c.childNodes.length, c.querySelector('template').innerHTML].join()", "11,3,<b>deep</b>"),
                    ("const t = made(), c = document.importNode(t.content, true); box.replaceChildren(c); [box.innerHTML === html, t.innerHTML === html].join()", "true,true"),
                    ("const d = document.createElement('div'); d.append(made()); told(d.cloneNode(true).firstChild)", TOLD),
                    // The contents themselves can move.
                    ("const t = made(); box.replaceChildren(t.content); [box.innerHTML === html, t.content.childNodes.length, t.innerHTML].join()", "true,0,"),
                    // Around, on and inside a template.
                    ("box.innerHTML = '<template>' + html + '</template>'; told(box.firstChild)", TOLD),
                    ("box.innerHTML = '<p></p>'; box.firstChild.outerHTML = '<template>' + html + '</template>'; told(box.firstChild)", TOLD),
                    ("box.innerHTML = ''; box.insertAdjacentHTML('beforeend', '<template>' + html + '</template>'); told(box.firstChild)", TOLD),
                    ("const t = made(); t.content.firstChild.outerHTML = '<u></u><s></s>'; [t.content.childNodes.length, t.content.firstChild.outerHTML].join()", "4,<u></u>"),
                    ("const t = made(); t.content.firstChild.insertAdjacentHTML('afterend', '<u></u>'); t.content.childNodes[1].outerHTML", "<u></u>"),
                    ("const t = made(); t.insertAdjacentHTML('beforeend', '<u></u>'); [t.firstChild.outerHTML, t.innerHTML === html].join()", "<u></u>,true"),
                    // What a template is in does not go into it.
                    ("const t = made(); fails(() => t.content.append(t))", "HierarchyRequestError"),
                    ("const t = made(); const d = document.createElement('div'); d.append(t); fails(() => t.content.querySelector('template').content.firstChild.append(d))", "HierarchyRequestError"),
                    ("const e = document.createElement('template'); let d = e.content; for (let i = 0; i < 40; i++) d = d.appendChild(document.createElement('div')); fails(() => d.append(e))", "HierarchyRequestError"),
                ] {
                    let told = eval(&document, &format!("(() => {{ {} }})()", returning(script)));
                    assert_eq!(told, expected, "{script}");
                }
            }

            #[test]
            fn contents_of_templates_are_told_to_observers_and_stay_inert() {
                let document = load(r#"<body><div id="box"></div>
                <template id="parsed"><script>ran.push('parsed')</script></template><script>
                    window.ran = [];
                    customElements.define('x-made', class extends HTMLElement { constructor() { super(); ran.push('made'); } });
                    const box = document.getElementById('box');
                    const t = document.createElement('template');
                    box.append(t);
                    new MutationObserver((all) => { for (const r of all) ran.push(r.target === t.content, r.addedNodes.length); }).observe(t.content, { childList: true });
                    t.innerHTML = '<x-made></x-made><script>ran.push("never")<\/script><template><script>ran.push("never")<\/script></template>';
                    ran.push('inert');
                    box.append(t.content.firstChild.cloneNode());
                    box.append(t.content.cloneNode(true).querySelector('script'), t.content.lastChild.content.cloneNode(true));
                    box.append(document.getElementById('parsed').content.cloneNode(true));
                    box.append(document.createRange().createContextualFragment('<script>ran.push("range")<\/script>'));
                </script></body>"#);
                assert_eq!(eval(&document, "ran.join()"), "inert,made,parsed,range,true,3");
            }

            #[test]
            fn a_template_and_its_contents_are_kept_and_freed_together() {
                let document = load(r#"<body><template id="t"><b>a</b></template></body>"#);
                // (A document whose template nobody holds, and one that only a node inside is held of.)
                eval(&document, "document.getElementById('t').content.firstChild.id; 0");
                document.collect_garbage().unwrap();
                assert_eq!(eval(&document, "document.getElementById('t').innerHTML"), "<b>a</b>");
                eval(&document, "(() => { const t = document.createElement('template'); t.innerHTML = '<i>1</i><i>2</i>'; window.kept = t.content.firstChild; window.frag = t.content; })(); 0");
                document.collect_garbage().unwrap();
                assert_eq!(eval(&document, "kept.nextSibling.outerHTML + (kept.parentNode === frag)"), "<i>2</i>true");
                eval(&document, "window.frag = null; 0");
                document.collect_garbage().unwrap();
                assert_eq!(eval(&document, "kept.nextSibling.outerHTML + kept.parentNode.nodeType"), "<i>2</i>11");
                let before = document.with_page(|hosted| hosted.page.borrow().memory_bytes()).unwrap();
                eval(&document, "for (let i = 0; i < 2000; i++) { const t = document.createElement('template'); t.innerHTML = '<i>' + 'x'.repeat(500) + '</i>'; t.content.firstChild.id; } 0");
                document.collect_garbage().unwrap();
                document.collect_garbage().unwrap();
                let after = document.with_page(|hosted| hosted.page.borrow().memory_bytes()).unwrap();
                assert!(after < before + 50_000, "{before} -> {after}");
            }

            #[test]
            fn markup_beside_and_in_an_element_is_parsed_as_what_is_there() {
                let document = load(r#"<body><table><tbody id="rows"><tr id="row"><td>1</td></tr></tbody></table><script>
                    window.rows = document.getElementById('rows');
                    window.row = document.getElementById('row');
                    window.fails = (f) => { try { f(); return 'nothing'; } catch (e) { return e.name; } };
                </script></body>"#);
                for (script, expected) in [
                    ("rows.insertAdjacentHTML('beforeend', '<tr><td>2</td></tr>'); rows.lastChild.outerHTML", "<tr><td>2</td></tr>"),
                    ("row.insertAdjacentHTML('beforebegin', '<tr><td>0</td></tr>'); rows.firstChild.outerHTML", "<tr><td>0</td></tr>"),
                    ("row.outerHTML = '<tr><td>new</td></tr>'; rows.childNodes[1].outerHTML", "<tr><td>new</td></tr>"),
                    ("fails(() => document.createElement('p').insertAdjacentHTML('afterend', 'x'))", "NoModificationAllowedError"),
                    ("fails(() => { document.documentElement.outerHTML = 'x'; })", "NoModificationAllowedError"),
                    ("fails(() => rows.insertAdjacentHTML('middle', 'x'))", "SyntaxError"),
                ] {
                    assert_eq!(eval(&document, script), expected, "{script}");
                }
            }

            #[test]
            fn the_body_has_handlers_of_the_window() {
                let document = load(r#"<head><script>
                    window.log = [];
                    addEventListener('load', () => log.push('head'));
                </script></head>
                <body onload="log.push('body:' + (this === window) + ':' + event.type)" onhashchange="log.push('hash')"
                    onerror="log.push([event, typeof source, typeof lineno, error && error.message].join('/')); return true" onclick="log.push('click')"><script>
                    addEventListener('load', () => log.push('late'));
                    window.tell = (target, type) => { log.length = 0; target.dispatchEvent(new Event(type)); return log.join(); };
                </script></body>"#);
                assert_eq!(eval(&document, "log.join()"), "head,body:true:load,late");
                assert_eq!(eval(&document, "tell(window, 'hashchange')"), "hash");
                // They are not the body's own; `onclick` is.
                assert_eq!(eval(&document, "tell(document.body, 'load') + tell(document.body, 'hashchange')"), "");
                assert_eq!(eval(&document, "tell(document.body, 'click')"), "click");
                assert_eq!(eval(&document, "tell(window, 'click')"), "");
                assert_eq!(eval(&document, "document.body.onload === window.onload && typeof onload"), "function");
                assert_eq!(eval(&document, "document.body.onload = () => log.push('new'); tell(window, 'load')"), "head,new,late");
                assert_eq!(eval(&document, "document.body.setAttribute('onload', \"log.push('set')\"); tell(window, 'load')"), "head,set,late");
                assert_eq!(eval(&document, "document.body.removeAttribute('onload'); tell(window, 'load') + window.onload"), "head,latenull");
                assert_eq!(
                    eval(&document, "log.length = 0; window.dispatchEvent(new ErrorEvent('error', { message: 'm', error: new Error('e'), cancelable: true })) + log.join()"),
                    "falsem/string/number/e"
                );
            }

            #[test]
            fn functions_and_variables_of_scripts_are_handlers_of_the_window() {
                let document = load(r#"<body><script>
                    window.log = [];
                    addEventListener('load', () => log.push('1'));
                    var onload = () => log.push('variable');
                    addEventListener('load', () => log.push('2'));
                </script><script>
                    function onresize() { log.push('declared'); }
                    addEventListener('resize', () => log.push('3'));
                </script></body>"#);
                assert_eq!(eval(&document, "log.join()"), "1,variable,2");
                assert_eq!(eval(&document, "log.length = 0; dispatchEvent(new Event('resize')); log.join()"), "declared,3");
                assert_eq!(eval(&document, "['onload' in window, 'onclick' in window, 'onfocusin' in window, 'ontouchstart' in window].join()"), "true,true,false,false");
            }

            #[test]
            fn intervals_keep_their_place_among_other_timers() {
                let document = load(r#"<body><script>
                    window.log = [];
                    const every = (name, ms, times) => {
                        const id = setInterval(() => { log.push(name); if (--times === 0) clearInterval(id); }, ms);
                        return id;
                    };
                    every('a', 2, 4); every('b', 4, 3); const c = every('c', 1, 9);
                    setTimeout(() => { log.push('stop'); clearInterval(c); }, 3);
                    // One that throws goes on.
                    let left = 2;
                    const bad = setInterval(() => { if (--left === 0) clearInterval(bad); log.push('bad'); throw new Error('x'); }, 5);
                </script></body>"#);
                while let Some(next) = document.next_wake().unwrap() {
                    document.tick(next).unwrap();
                }
                assert_eq!(eval(&document, "log.join('')"), "cacstopbabadababadb");
            }

            #[test]
            fn delays_of_timers_are_numbers_of_32_bits() {
                let document = load(r#"<body><script>
                    window.log = [];
                    const set = (name, ms) => setTimeout(() => log.push(name + '@' + performance.now()), ms);
                    set('infinity', Infinity); set('nan', NaN); set('none'); set('minus', -5); set('text', '7');
                    set('part', 3.9); set('wrapped', 2 ** 31); set('around', 2 ** 32 + 2); set('object', { valueOf: () => 5 });
                    const id = setInterval(() => { log.push('interval@' + performance.now()); clearInterval(id); }, Infinity);
                    try { setTimeout(() => {}, Symbol()); } catch (e) { log.push(e.name); }
                </script></body>"#);
                while let Some(next) = document.next_wake().unwrap() {
                    document.tick(next).unwrap();
                }
                assert_eq!(
                    eval(&document, "log.join()"),
                    "TypeError,infinity@0,nan@0,none@0,minus@0,wrapped@0,interval@1,around@2,part@3,object@5,text@7"
                );
            }

            #[test]
            fn signals_time_out_after_a_number() {
                let document = load(r#"<body><script>
                    window.log = [];
                    for (const ms of ["100", 7.9, 0, null]) AbortSignal.timeout(ms).addEventListener("abort", () => log.push(ms + "@" + performance.now()));
                    for (const ms of [-1, NaN, Infinity, undefined]) try { AbortSignal.timeout(ms); } catch (e) { log.push(e.name); }
                </script></body>"#);
                while let Some(next) = document.next_wake().unwrap() {
                    document.tick(next).unwrap();
                }
                assert_eq!(
                    eval(&document, "log.join()"),
                    "TypeError,TypeError,TypeError,TypeError,0@0,null@0,7.9@7,100@100"
                );
            }

            #[test]
            fn disclosures_toggle_with_events_and_activations() {
                let document = load(r#"<body><details id="d"><summary id="s">More</summary><p>hidden body</p></details>
                    <script>window.toggles = 0; document.getElementById('d').addEventListener('toggle', () => toggles++);</script></body>"#);
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(!text(&snapshot).contains("hidden body"));
                let summary = node_of(&document, "s");
                let outcome = document.dispatch(InputEvent::Activate { node: summary }).unwrap();
                assert!(matches!(outcome.activations.as_slice(), [Activation::Toggled { open: true, .. }]), "{outcome:?}");
                assert_eq!(eval(&document, "toggles + ':' + document.getElementById('d').open"), "1:true");
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(text(&snapshot).contains("hidden body"));
                // Clicking the painted summary text closes it again.
                let label = snapshot.runs.iter().find(|run| run.text.contains("More")).expect("summary text").origin;
                let outcome = document.dispatch(InputEvent::Click { point: label }).unwrap();
                assert!(matches!(outcome.activations.as_slice(), [Activation::Toggled { open: false, .. }]), "{outcome:?}");
                assert_eq!(eval(&document, "toggles + ':' + document.getElementById('d').open"), "2:false");
                assert!(!text(&document.layout(Viewport::new(40, 10))).contains("hidden body"));
            }

            #[test]
            fn layout_queries_report_the_painted_cell_grid() {
                let document = load(r#"<body><div id="box" style="border: 1px solid">boxed text</div><script>
                    window.observed = [];
                    new ResizeObserver((entries) => entries.forEach((e) => observed.push(e.contentRect.width))).observe(document.getElementById('box'));
                    window.mutations = [];
                    new MutationObserver((records) => records.forEach((r) => mutations.push(r.type + ':' + (r.attributeName || r.addedNodes.length)))).observe(document.body, { subtree: true, childList: true, attributes: true });
                </script></body>"#);
                let viewport = Viewport::new(30, 10);
                let snapshot = document.layout(viewport);
                let node = node_of(&document, "box");
                let painted = snapshot
                    .boxes
                    .iter()
                    .find(|b| b.node == node)
                    .map(|b| b.rect)
                    .expect("box painted");
                let cell = viewport.cell_px;
                let rect = eval(&document, "JSON.stringify(document.getElementById('box').getBoundingClientRect())");
                let expected = if PIXEL_GEOMETRY {
                    // The 240px viewport less the body's 8px margins; one line of the
                    // system serif font (line-height: normal) between 1px borders.
                    let height: f64 = rect
                        .split("\"height\":")
                        .nth(1)
                        .and_then(|rest| rest.split(',').next())
                        .and_then(|value| value.parse().ok())
                        .expect("height");
                    assert!((18.0..=26.0).contains(&height), "{rect}");
                    format!("{{\"x\":8,\"y\":8,\"width\":224,\"height\":{height},")
                } else {
                    format!(
                        "{{\"x\":{},\"y\":{},\"width\":{},\"height\":{},",
                        painted.col * u32::from(cell.width),
                        painted.row * u32::from(cell.height),
                        painted.width * u32::from(cell.width),
                        painted.height * u32::from(cell.height)
                    )
                };
                assert!(rect.starts_with(&expected), "{rect} vs {expected}");
                let width = if PIXEL_GEOMETRY {
                    224
                } else {
                    painted.width * u32::from(cell.width)
                };
                assert_eq!(eval(&document, "observed.join(',')"), width.to_string());
                let _ = document.layout(Viewport::new(20, 10));
                assert_eq!(eval(&document, "observed.length"), "2");
                eval(&document, "document.getElementById('box').setAttribute('data-x', '1'); document.body.appendChild(document.createElement('p'));");
                assert_eq!(eval(&document, "mutations.join(',')"), "attributes:data-x,childList:1");
                assert_eq!(eval(&document, "getComputedStyle(document.getElementById('box')).display"), "block");
            }

            #[test]
            fn media_queries_follow_the_host_color_scheme() {
                let document = load(r#"<body><script>
                    window.query = matchMedia('(prefers-color-scheme: dark)');
                    window.changed = 0;
                    query.addEventListener('change', () => changed++);
                </script></body>"#);
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(eval(&document, "query.matches"), "false");
                let _ = document.layout(Viewport::new(40, 10).with_color_scheme(ColorScheme::Dark));
                assert_eq!(eval(&document, "query.matches + ':' + changed"), "true:1");
                assert_eq!(eval(&document, "matchMedia('(min-width: 200px)').matches"), "true");
            }

            #[test]
            fn console_storage_and_navigation_reach_the_host() {
                let log = Arc::new(Log::default());
                let store = Arc::new(Store::default());
                let open = |source: &str| {
                    engine()
                        .with_console(Arc::clone(&log) as _)
                        .with_storage(Arc::clone(&store) as _)
                        .load(source, Some("https://pages.local/guide/"), PagePolicy::default())
                        .unwrap()
                };
                let first = open("<body><script>console.log('hello', {a: 1}); localStorage.setItem('visits', '1'); throw new Error('boom');</script><p>static</p></body>");
                let snapshot = first.layout(Viewport::new(40, 5));
                let messages = log.0.lock().unwrap().clone();
                assert!(messages.iter().any(|m| m.level == ConsoleLevel::Info && m.text == "hello {\"a\":1}"), "{messages:?}");
                assert!(messages.iter().any(|m| m.level == ConsoleLevel::Error && m.text.contains("boom")), "{messages:?}");
                assert!(text(&snapshot).contains("static"));
                let second = open("<body><script>window.visits = localStorage.getItem('visits'); location.href = 'other.html';</script></body>");
                assert_eq!(eval(&second, "visits"), "1");
                assert_eq!(
                    second.take_activations().unwrap(),
                    vec![Activation::Navigate { href: "https://pages.local/guide/other.html".into(), replace: true }]
                );
                // Storage is bounded.
                let small = engine()
                    .load(
                        "<body></body>",
                        None,
                        PagePolicy {
                            limits: ResourceLimits { storage_bytes: 16, ..ResourceLimits::default() },
                            ..PagePolicy::default()
                        },
                    )
                    .unwrap();
                assert_eq!(
                    eval(&small, "try { localStorage.setItem('k', 'x'.repeat(64)); 'stored' } catch (e) { e.name }"),
                    "QuotaExceededError"
                );
            }

            #[test]
            fn network_requests_follow_the_page_policy() {
                let resolver = |request: &AssetRequest| -> Option<Vec<u8>> {
                    match request.url.as_str() {
                        "https://pages.local/guide/data.json" => Some(br#"{"rows":[1,2,3]}"#.to_vec()),
                        "https://api.example/x.json" => Some(b"{\"remote\":true}".to_vec()),
                        _ => None,
                    }
                };
                let page = r#"<body><script>
                    window.results = [];
                    fetch('data.json').then((r) => r.json()).then((d) => results.push('local:' + d.rows.length));
                    fetch('https://api.example/x.json').then((r) => r.json()).then(() => results.push('remote'), (e) => results.push('denied'));
                    const xhr = new XMLHttpRequest(); xhr.open('GET', 'https://api.example/x.json'); xhr.onerror = () => results.push('xhr-denied'); xhr.onload = () => results.push('xhr-ok'); xhr.send();
                </script></body>"#;
                let denied = engine().with_resolver(Arc::new(resolver)).load(page, Some("https://pages.local/guide/"), PagePolicy::default()).unwrap();
                denied.tick(Duration::from_millis(1)).unwrap();
                let mut results: Vec<String> = eval(&denied, "results.join(',')").split(',').map(String::from).collect();
                results.sort();
                assert_eq!(results, ["denied", "local:3", "xhr-denied"]);
                let allowed = engine()
                    .with_resolver(Arc::new(resolver))
                    .load(page, Some("https://pages.local/guide/"), PagePolicy {
                        network: NetworkPolicy::Allow { hosts: ["api.example".to_string()].into() },
                        ..PagePolicy::default()
                    })
                    .unwrap();
                allowed.tick(Duration::from_millis(1)).unwrap();
                let mut results: Vec<String> = eval(&allowed, "results.join(',')").split(',').map(String::from).collect();
                results.sort();
                assert_eq!(results, ["local:3", "remote", "xhr-ok"]);
            }

            #[test]
            fn scripts_off_renders_the_static_page() {
                let document = engine()
                    .load(
                        r#"<body><p id="p">static text</p><script>document.getElementById('p').textContent = 'scripted';</script></body>"#,
                        None,
                        PagePolicy { script: ScriptPolicy::Off, ..PagePolicy::default() },
                    )
                    .unwrap();
                assert!(!document.scripts_running().unwrap());
                assert!(document.evaluate("1").is_err());
                let snapshot = document.layout(Viewport::new(40, 5));
                assert!(text(&snapshot).contains("static text"));
                assert!(!text(&snapshot).contains("scripted"));
            }

            #[test]
            fn messages_say_where_they_come_from() {
                let source = [
                    "<!doctype html>",
                    "<body><p>x</p>",
                    "<script>console.log('one'); window.say = (what) =>",
                    "  console.log(what);",
                    "</script>",
                    "<p>y</p><script>",
                    "",
                    "say('two');",
                    "onerror = (message, file, line) => { window.seen = file + ':' + line; };",
                    "const fail = () => { null.x; };",
                    "document.write('<script>\\nconsole.warn(\"written\")<\\/script>\\n\\n');",
                    "</script>",
                    "<script>",
                    "Promise.reject(new Error('later')); console.error('three');",
                    "fail();",
                    "</script></body>",
                ];
                for ends in ["\n", "\r\n"] {
                    let document = engine()
                        .load(&source.join(ends), Some("https://app.test/page.html"), PagePolicy::default())
                        .unwrap();
                    let places: Vec<String> = document
                        .take_console()
                        .unwrap()
                        .iter()
                        .map(|message| {
                            let text: String = message.text.chars().take_while(|&c| c != '\n').collect();
                            let place = message.source.as_ref().map(|place| format!("{}:{}", place.url, place.line));
                            format!("{text} @{}", place.unwrap_or_default())
                        })
                        .collect();
                    let known = stringify!($name) == "native" && cfg!(feature = "bmux_js");
                    let expected = [
                        ("one", 3),
                        // (Where it is logged, not who asked for it.)
                        ("two", 4),
                        ("written", 2),
                        ("three", 14),
                        ("Uncaught TypeError: Cannot read properties of null (reading 'x')", 10),
                        ("Uncaught (in promise) Error: later", 14),
                    ];
                    if known {
                        let expected: Vec<String> = expected
                            .iter()
                            .map(|(text, line)| format!("{text} @https://app.test/page.html:{line}"))
                            .collect();
                        assert_eq!(places, expected);
                        assert_eq!(eval(&document, "seen"), "https://app.test/page.html:10");
                    } else {
                        assert_eq!(places.len(), expected.len(), "{places:?}");
                    }
                }
            }

            #[test]
            fn runaway_scripts_are_interrupted_and_then_stopped() {
                let log = Arc::new(Log::default());
                let policy = PagePolicy {
                    limits: ResourceLimits { script_turn_ms: 100, ..ResourceLimits::default() },
                    ..PagePolicy::default()
                };
                let document = engine()
                    .with_console(Arc::clone(&log) as _)
                    .load(
                        r#"<body><p id="p">before</p><script>while (true) {}</script>
                        <script>document.getElementById('p').textContent = 'after'; setInterval(() => { for (;;) {} }, 1);</script></body>"#,
                        None,
                        policy,
                    )
                    .unwrap();
                // The runaway script was interrupted; the next one still ran.
                assert!(text(&document.layout(Viewport::new(40, 5))).contains("after"));
                assert!(document.scripts_running().unwrap());
                for ms in 1..=4 {
                    document.tick(Duration::from_millis(ms * 10)).unwrap();
                }
                assert!(!document.scripts_running().unwrap());
                let messages = log.0.lock().unwrap().clone();
                assert!(messages.iter().any(|m| m.text.contains("CPU budget")), "{messages:?}");
                assert!(messages.iter().any(|m| m.text.starts_with("scripts stopped")), "{messages:?}");
                // The render is preserved.
                assert!(text(&document.layout(Viewport::new(40, 5))).contains("after"));
            }

            #[test]
            fn a_page_whose_scripts_are_stopped_is_shown_to_its_end() {
                let policy = PagePolicy {
                    limits: ResourceLimits { script_memory_bytes: 48 * 1024 * 1024, ..ResourceLimits::default() },
                    ..PagePolicy::default()
                };
                let document = engine()
                    .load(
                        r#"<body><p>first</p><script>
                        const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));
                        </script><p>second</p><script>document.body.textContent = 'not run';</script><p>third</p></body>"#,
                        None,
                        policy,
                    )
                    .unwrap();
                assert!(!document.scripts_running().unwrap());
                let shown = text(&document.layout(Viewport::new(40, 9)));
                for part in ["first", "second", "third"] {
                    assert!(shown.contains(part), "{shown}");
                }
                assert!(!shown.contains("not run"), "{shown}");
            }

            #[test]
            fn exceeding_the_memory_bound_stops_scripts_and_keeps_the_render() {
                let policy = PagePolicy {
                    limits: ResourceLimits { script_memory_bytes: 48 * 1024 * 1024, ..ResourceLimits::default() },
                    ..PagePolicy::default()
                };
                let document = engine()
                    .load(
                        r#"<body><p id="p">kept</p><script>
                        document.getElementById('p').textContent = 'kept by script';
                        const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));
                        </script></body>"#,
                        None,
                        policy,
                    )
                    .unwrap();
                assert!(!document.scripts_running().unwrap());
                let console = document.take_console().unwrap();
                assert!(console.iter().any(|m| m.text.contains("memory")), "{console:?}");
                assert!(text(&document.layout(Viewport::new(40, 5))).contains("kept by script"));
            }

            /// Overflowing the worker's stack would abort the whole process.
            #[test]
            fn source_nested_past_the_stack_throws_and_the_page_goes_on() {
                let document = load(r#"<body><script>
                    const n = 200000;
                    window.outcomes = [
                        '('.repeat(n) + '1' + ')'.repeat(n),
                        '['.repeat(n) + ']'.repeat(n),
                        '!'.repeat(n) + '1',
                        '{'.repeat(n) + '}'.repeat(n),
                        'class extends '.repeat(n) + 'Object' + '{}'.repeat(n),
                    ].map((source) => {
                        try { (0, eval)(source); return 'ran'; } catch (e) { return 'threw'; }
                    });
                </script></body>"#);
                assert_eq!(eval(&document, "outcomes[0]"), "threw");
                assert_eq!(eval(&document, "outcomes.length + (() => 1)()"), "6");
                assert!(document.scripts_running().unwrap());
            }

            #[test]
            fn detached_nodes_with_listeners_are_freed_and_connected_ones_kept() {
                let document = load(r#"<body><script>
                    window.ids = [];
                    for (let i = 0; i < 2000; i++) {
                        const el = document.createElement('div');
                        el.appendChild(document.createTextNode('x' + i));
                        el.addEventListener('click', () => el.remove());
                        if (i < 20) ids.push(__bmux.nodeId(el));
                    }
                    const kept = document.createElement('button');
                    kept.id = 'kept';
                    kept.textContent = 'kept';
                    kept.addEventListener('click', () => { window.keptClicked = true; });
                    document.body.appendChild(kept);
                </script></body>"#);
                let ids: Vec<u64> = eval(&document, "ids.join(',')")
                    .split(',')
                    .map(|id| id.parse().unwrap())
                    .collect();
                assert_eq!(ids.len(), 20);
                document.collect_garbage().unwrap();
                let alive = document
                    .with_page(move |hosted| {
                        let page = hosted.page.borrow();
                        ids.iter()
                            .filter(|&&id| page.kind(bmux_html::models::NodeId(id)).is_some())
                            .count()
                    })
                    .unwrap();
                assert_eq!(alive, 0, "detached nodes survived collection");
                assert_eq!(eval(&document, "__bmux.listenedCount()"), "1");
                let _ = document.layout(Viewport::new(40, 10));
                document.dispatch(InputEvent::Click { point: cell_of(&document, "kept") }).unwrap();
                assert_eq!(eval(&document, "window.keptClicked === true"), "true");
            }

            #[test]
            fn listeners_dedupe_run_once_and_come_off() {
                let document = load(r#"<body><button id="b">Go</button><script>
                    window.log = [];
                    const b = document.getElementById('b');
                    const twice = () => log.push('twice');
                    b.addEventListener('click', twice);
                    b.addEventListener('click', twice);
                    b.addEventListener('click', twice, true);
                    b.addEventListener('click', () => log.push('once'), { once: true });
                    const gone = () => log.push('gone');
                    b.addEventListener('click', gone);
                    b.removeEventListener('click', gone);
                    const controller = new AbortController();
                    b.addEventListener('click', () => log.push('aborted'), { signal: controller.signal });
                    controller.abort();
                    b.addEventListener('click', { handleEvent(e) { log.push('object:' + e.type + ':' + (e.currentTarget === b)); } });
                    document.body.addEventListener('click', (e) => log.push('body:' + e.eventPhase + ':' + (e.target === b)));
                </script></body>"#);
                let _ = document.layout(Viewport::new(40, 10));
                let button = cell_of(&document, "b");
                document.dispatch(InputEvent::Click { point: button }).unwrap();
                document.dispatch(InputEvent::Click { point: button }).unwrap();
                assert_eq!(
                    eval(&document, "log.join()"),
                    "twice,twice,once,object:click:true,body:3:true,twice,twice,object:click:true,body:3:true"
                );
                // Removing the capturing one leaves the other.
                eval(&document, "b.removeEventListener('click', twice, { capture: true }); log = []; 0");
                document.dispatch(InputEvent::Click { point: button }).unwrap();
                assert_eq!(eval(&document, "log.join()"), "twice,object:click:true,body:3:true");
            }

            #[test]
            fn replaced_children_are_freed_unless_a_wrapper_keeps_them() {
                let document = load(r#"<body><ul id="list"></ul><script>
                    const list = document.getElementById('list');
                    window.ids = [];
                    for (let i = 0; i < 20; i++) {
                        const li = document.createElement('li');
                        li.textContent = 'row ' + i;
                        list.appendChild(li);
                        ids.push(__bmux.nodeId(li), __bmux.nodeId(li.firstChild));
                    }
                    window.kept = document.createElement('b');
                    kept.appendChild(document.createTextNode('kept'));
                    list.appendChild(kept);
                    window.keptIds = [__bmux.nodeId(kept), __bmux.nodeId(kept.firstChild)].join(',');
                    list.textContent = 'cleared';
                </script></body>"#);
                let parse = |text: String| -> Vec<u64> {
                    text.split(',').map(|id| id.parse().unwrap()).collect()
                };
                let ids = parse(eval(&document, "ids.join(',')"));
                let kept = parse(eval(&document, "keptIds"));
                document.collect_garbage().unwrap();
                let (freed, alive) = document
                    .with_page(move |hosted| {
                        let page = hosted.page.borrow();
                        let live = |id: &u64| page.kind(bmux_html::models::NodeId(*id)).is_some();
                        (ids.iter().filter(|id| !live(id)).count(), kept.iter().all(live))
                    })
                    .unwrap();
                assert_eq!(freed, 40, "replaced children survived collection");
                assert!(alive, "a wrapper's subtree was freed");
                assert_eq!(
                    eval(&document, "[list.firstChild.data, kept.parentNode, kept.textContent].join()"),
                    "cleared,,kept"
                );
            }

            #[test]
            fn handler_properties_outlive_their_wrappers() {
                let document = load(r#"<body><p id="out">idle</p><button id="b">Go</button>
                <script>
                    document.getElementById('b').onclick = () => {
                        document.getElementById('out').textContent = 'clicked';
                    };
                    document.getElementById('b').onmouseover = () => { window.hovered = true; };
                </script></body>"#);
                let _ = document.layout(Viewport::new(40, 10));
                // Nothing in the page holds the button's wrapper any more.
                document.collect_garbage().unwrap();
                let button = cell_of(&document, "b");
                document.dispatch(InputEvent::Click { point: button }).unwrap();
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(text(&snapshot).contains("clicked"), "{}", text(&snapshot));
                assert_eq!(eval(&document, "typeof document.getElementById('b').onclick"), "function");
                document
                    .dispatch(InputEvent::Pointer {
                        action: bmux_html::models::PointerAction::Move,
                        point: button,
                        button: bmux_html::models::PointerButton::Primary,
                        modifiers: Modifiers::default(),
                    })
                    .unwrap();
                assert_eq!(eval(&document, "window.hovered === true"), "true");
                eval(&document, "document.getElementById('b').onclick = null; 0");
                eval(&document, "document.getElementById('out').textContent = 'reset'; 0");
                document.dispatch(InputEvent::Click { point: button }).unwrap();
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(text(&snapshot).contains("reset"), "{}", text(&snapshot));
            }

            #[test]
            fn range_inputs_paint_a_track_and_follow_keys_and_the_pointer() {
                let document = load(r#"<body><input id="r" type="range" min="0" max="10" value="4">
                <p id="v">none</p>
                <script>
                    window.changes = 0;
                    const r = document.getElementById('r');
                    r.oninput = (e) => { document.getElementById('v').textContent = 'v' + e.target.value; };
                    r.addEventListener('change', () => { window.changes += 1; });
                </script></body>"#);
                let snapshot = document.layout(Viewport::new(40, 10));
                let track = snapshot
                    .runs
                    .iter()
                    .find(|run| run.text.contains('●'))
                    .expect("a painted track")
                    .clone();
                assert!(track.text.starts_with('━'), "{track:?}");
                assert!(track.text.ends_with('─'), "{track:?}");
                let width = track.rect().width;
                let range = node_of(&document, "r");
                document.dispatch(InputEvent::Focus { node: Some(range) }).unwrap();
                key(&document, "ArrowRight");
                assert_eq!(eval(&document, "r.value"), "5");
                assert_eq!(eval(&document, "changes"), "1");
                key(&document, "End");
                assert_eq!(eval(&document, "r.value"), "10");
                key(&document, "Home");
                assert_eq!(eval(&document, "r.value"), "0");
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(text(&snapshot).contains("v0"), "{}", text(&snapshot));
                // A click on the track's last cell sets the largest value.
                let end = CellPoint::new(track.origin.col + width - 1, track.origin.row);
                document.dispatch(InputEvent::Click { point: end }).unwrap();
                assert_eq!(eval(&document, "r.value"), "10");
                assert_eq!(eval(&document, "changes"), "4");
                // A drag follows the pointer and changes once, on release.
                let pointer = |action, point| {
                    document
                        .dispatch(InputEvent::Pointer {
                            action,
                            point,
                            button: bmux_html::models::PointerButton::Primary,
                            modifiers: Modifiers::default(),
                        })
                        .unwrap();
                };
                use bmux_html::models::PointerAction;
                pointer(PointerAction::Down, end);
                // A layout between the press and the drag, as hosts lay out after each input.
                let _ = document.layout(Viewport::new(40, 10));
                let moved = document
                    .dispatch(InputEvent::Pointer {
                        action: PointerAction::Move,
                        point: track.origin,
                        button: bmux_html::models::PointerButton::Primary,
                        modifiers: Modifiers::default(),
                    })
                    .unwrap();
                assert!(moved.dirty.layout, "the drag changed the document: {moved:?}");
                assert_eq!(eval(&document, "r.value"), "0");
                assert_eq!(eval(&document, "changes"), "4");
                pointer(PointerAction::Up, CellPoint::new(track.origin.col, track.origin.row + 3));
                assert_eq!(eval(&document, "r.value"), "0");
                assert_eq!(eval(&document, "changes"), "5");
                let snapshot = document.layout(Viewport::new(40, 10));
                let painted = snapshot.runs.iter().find(|run| run.text.contains('●')).unwrap();
                assert!(painted.text.starts_with('●'), "{painted:?}");
            }

            #[test]
            fn wheel_turns_reach_the_element_under_the_pointer() {
                let document = load(r#"<body><div id="pane">scroll me</div><script>
                    document.getElementById('pane').addEventListener('wheel', (e) => {
                        window.wheel = e.deltaY > 0 ? 'down' : 'up';
                    });
                </script></body>"#);
                let _ = document.layout(Viewport::new(40, 10));
                document
                    .dispatch(InputEvent::Wheel {
                        point: cell_of(&document, "pane"),
                        delta_cols: 0,
                        delta_rows: 3,
                        modifiers: Modifiers::default(),
                    })
                    .unwrap();
                assert_eq!(eval(&document, "wheel"), "down");
            }
        }
    };
}

#[cfg(feature = "simulator")]
script_suite!(simulator, HtmlEngine::simulator(), false);

#[cfg(feature = "native")]
script_suite!(native, HtmlEngine::native(), true);
