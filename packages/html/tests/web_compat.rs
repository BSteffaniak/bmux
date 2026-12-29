//! Web APIs real sites rely on beyond the SPA essentials, on every enabled DOM backend:
//! exception reporting that never aborts the caller (listeners, timers, frames, observers,
//! microtasks, unhandled rejections), `Blob` / `File` / `FileReader` / `FormData` and blob
//! URLs, `navigator.sendBeacon`, `performance` (timing, entries, marks and measures,
//! `PerformanceObserver`), page visibility, `crypto`, and a fetch-and-swap SPA router of the
//! HyperChad kind, including the real HyperChad runtime.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{
    Activation, CellPoint, ConsoleLevel, ConsoleMessage, InputEvent, NetworkPolicy, PagePolicy,
    Viewport,
};
use bmux_html::{AssetRequest, Document, HtmlEngine, NetworkHooks};

const BASE: &str = "https://site.test/docs";

/// HyperChad's browser runtime (MoosicBox `packages/hyperchad`, MPL-2.0); see
/// `tests/libraries/README.md`.
const HYPERCHAD: &str = include_str!("libraries/hyperchad-d0eb3ba5.min.js");

fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
        #[cfg(feature = "native")]
        HtmlEngine::native(),
    ]
}

fn assets(request: &AssetRequest) -> Option<Vec<u8>> {
    let body: &str = match request.url.as_str() {
        "https://site.test/docs/next" => {
            "<head><title>Next</title></head><body><nav><a id=\"back\" href=\"/docs\">Back</a></nav>\
             <main id=\"main\">next page</main><script>window.swappedScriptRan = true;</script></body>"
        }
        "https://site.test/docs" => {
            "<head><title>Docs</title></head><body><nav><a id=\"go\" href=\"/docs/next\">Next page</a></nav>\
             <main id=\"main\">docs home</main></body>"
        }
        "https://site.test/js/hyperchad.min.js" => HYPERCHAD,
        "https://site.test/data.txt" => "fetched text",
        _ => return None,
    };
    Some(body.as_bytes().to_vec())
}

fn load_with(engine: HtmlEngine, source: &str, policy: PagePolicy) -> Document {
    let document = engine
        .with_resolver(Arc::new(assets))
        .load(source, Some(BASE), policy)
        .expect("load");
    let _ = document.layout(Viewport::new(60, 12));
    settle(&document);
    document
}

fn load(engine: HtmlEngine, source: &str) -> Document {
    load_with(engine, source, PagePolicy::default())
}

/// Run due timers and frames until nothing is scheduled soon.
fn settle(document: &Document) {
    for ms in 1..400 {
        document.tick(Duration::from_millis(ms)).unwrap();
        if document
            .next_wake()
            .unwrap()
            .is_none_or(|wake| wake > Duration::from_secs(5))
        {
            break;
        }
    }
}

fn eval(document: &Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

fn errors(console: &[ConsoleMessage]) -> Vec<&str> {
    console
        .iter()
        .filter(|m| m.level == ConsoleLevel::Error)
        .map(|m| m.text.as_str())
        .collect()
}

fn cell_of(document: &Document, id: &str) -> CellPoint {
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

#[test]
fn listener_exceptions_are_reported_and_never_reach_the_dispatcher() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><div id="t"></div><script>
            window.out = [];
            window.addEventListener('error', (e) => out.push('error:' + (e instanceof ErrorEvent) + ':' + e.message + ':' + (e.error instanceof TypeError)));
            const t = document.getElementById('t');
            t.addEventListener('ping', () => { throw new TypeError('first'); });
            t.addEventListener('ping', () => out.push('second'));
            t.addEventListener('ping', { handleEvent() { throw new RangeError('third'); } });
            t.onping = null;
            const target = new EventTarget();
            target.addEventListener('x', () => { throw new Error('plain target'); });
            target.addEventListener('x', () => out.push('plain second'));
            try {
              out.push('returned:' + t.dispatchEvent(new CustomEvent('ping', { cancelable: true })));
              out.push('returned:' + target.dispatchEvent(new Event('x')));
            } catch (e) {
              out.push('caught ' + e);
            }
            </script></body>"#,
        );
        assert_eq!(
            eval(&document, "out.join('|')"),
            "error:true:TypeError: first:true|second|error:true:RangeError: third:false|returned:true|\
             error:true:Error: plain target:false|plain second|returned:true"
        );
        let console = document.take_console().unwrap();
        let errors = errors(&console);
        assert_eq!(errors.len(), 3, "{console:?}");
        assert!(
            errors[0].starts_with("Uncaught TypeError: first"),
            "{errors:?}"
        );
        // bmux_js does not record `Error.prototype.stack` yet.
        if !cfg!(feature = "bmux_js") {
            assert!(
                errors[0].contains("at "),
                "the report carries the stack: {errors:?}"
            );
        }
    }
}

#[test]
fn fragment_parsed_scripts_never_run_but_written_and_created_ones_do() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><div id="host"></div><script>
            window.out = [];
            const host = document.getElementById('host');
            host.innerHTML = '<script>out.push("innerHTML")<\/script>';
            host.insertAdjacentHTML('beforeend', '<script>out.push("adjacent")<\/script>');
            const holder = document.createElement('div');
            holder.innerHTML = '<script>out.push("moved")<\/script>';
            host.appendChild(holder.firstChild);
            const created = document.createElement('script');
            created.textContent = 'out.push("created")';
            host.appendChild(created);
            window.addEventListener('load', () => document.write('<script>out.push("written")<\/script>'));
            </script></body>"#,
        );
        assert_eq!(eval(&document, "out.join('|')"), "created|written");
    }
}

#[test]
fn pointer_event_offsets_are_relative_to_the_target_box() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><p>first line</p><button id="b">press here</button><script>
            window.out = [];
            document.getElementById('b').addEventListener('click', (e) => {
              const r = e.target.getBoundingClientRect();
              out.push(e.offsetX === e.clientX - r.left, e.offsetY === e.clientY - r.top);
              e.offsetX = 7;
              out.push(e.offsetX);
            });
            </script></body>"#,
        );
        document
            .dispatch(InputEvent::Click {
                point: cell_of(&document, "b"),
            })
            .unwrap();
        assert_eq!(eval(&document, "out.join('|')"), "true|true|7");
    }
}

#[test]
fn error_events_follow_the_onerror_contract_and_can_be_canceled() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><script>
            window.out = [];
            window.onerror = function (message, source, line, column, error) {
              out.push([message, typeof source, typeof line, typeof column, error && error.message].join(','));
              return true;
            };
            setTimeout(() => { throw new Error('in timer'); }, 0);
            </script><script>
            throw new SyntaxError('top level');
            </script></body>"#,
        );
        assert_eq!(
            eval(&document, "out.join('|')"),
            "SyntaxError: top level,string,number,number,top level|Error: in timer,string,number,number,in timer"
        );
        let console = document.take_console().unwrap();
        assert!(
            errors(&console).is_empty(),
            "onerror returning true cancels the console report: {console:?}"
        );
        // An exception in an error listener is only logged, not re-dispatched.
        eval(
            &document,
            "window.onerror = null; window.addEventListener('error', () => { throw new Error('in listener'); }); \
             setTimeout(() => { throw new Error('again'); }, 0); 1",
        );
        settle(&document);
        let console = document.take_console().unwrap();
        let errors = errors(&console);
        assert_eq!(errors.len(), 2, "{console:?}");
        assert!(errors.iter().any(|e| e.contains("in listener")));
        assert!(errors.iter().any(|e| e.contains("again")));
        assert_eq!(eval(&document, "typeof reportError"), "function");
    }
}

#[test]
fn callbacks_from_the_event_loop_are_isolated() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><div id="t"></div><script>
            window.out = [];
            window.addEventListener('error', (e) => out.push('error:' + e.error.message));
            setTimeout(() => { throw new Error('timer'); }, 0);
            setTimeout(() => out.push('timer2'), 0);
            requestAnimationFrame(() => { throw new Error('frame'); });
            requestAnimationFrame(() => out.push('frame2'));
            queueMicrotask(() => { throw new Error('microtask'); });
            queueMicrotask(() => out.push('microtask2'));
            new MutationObserver(() => { throw new Error('observer'); }).observe(document.getElementById('t'), { attributes: true });
            new MutationObserver(() => out.push('observer2')).observe(document.getElementById('t'), { attributes: true });
            document.getElementById('t').setAttribute('data-x', '1');
            </script></body>"#,
        );
        let out = eval(&document, "out.join('|')");
        for expected in [
            "error:timer",
            "timer2",
            "error:frame",
            "frame2",
            "error:microtask",
            "microtask2",
            "error:observer",
            "observer2",
        ] {
            assert!(out.split('|').any(|x| x == expected), "{expected} in {out}");
        }
        let console = document.take_console().unwrap();
        assert_eq!(errors(&console).len(), 4, "{console:?}");
    }
}

#[test]
fn unhandled_rejections_fire_unhandledrejection_and_reach_the_console() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><script>
            window.out = [];
            window.addEventListener('unhandledrejection', (e) => {
              out.push('unhandled:' + (e instanceof PromiseRejectionEvent) + ':' + e.reason.message + ':' + (e.promise instanceof Promise));
              if (e.reason.message === 'quiet') e.preventDefault();
            });
            Promise.reject(new Error('loud'));
            Promise.reject(new Error('quiet'));
            Promise.reject(new Error('handled')).catch(() => out.push('caught'));
            (async () => { throw new Error('async'); })();
            </script></body>"#,
        );
        let out = eval(&document, "out.join('|')");
        for expected in [
            "caught",
            "unhandled:true:loud:true",
            "unhandled:true:quiet:true",
            "unhandled:true:async:true",
        ] {
            assert!(out.split('|').any(|x| x == expected), "{expected} in {out}");
        }
        assert!(!out.contains("handled:true:handled"), "{out}");
        let console = document.take_console().unwrap();
        let errors = errors(&console);
        assert_eq!(errors.len(), 2, "{console:?}");
        assert!(
            errors
                .iter()
                .all(|e| e.starts_with("Uncaught (in promise) Error: ")),
            "{errors:?}"
        );
    }
}

#[test]
fn blobs_files_readers_and_form_data_follow_the_file_api() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><form id="f"><input name="a" value="1"><input type="checkbox" name="c" checked>
            <input type="checkbox" name="d"><select name="s"><option>x</option><option selected>y</option></select>
            <textarea name="t">line</textarea><input name="off" disabled value="no"></form><script>
            window.out = [];
            const b = new Blob(['héllo ', new Uint8Array([119, 111]), new Blob(['rld'])], { type: 'Text/Plain' });
            out.push(b.size, b.type, b instanceof Blob, Object.prototype.toString.call(b));
            out.push(new Blob(['abc'], { type: 'badé' }).type === '');
            const s = b.slice(-5, -1, 'x/y');
            const f = new File(['data'], 'name.txt', { type: 'text/plain', lastModified: 42 });
            out.push(f.name, f.lastModified, f instanceof Blob, f.size);
            const fd = new FormData(document.getElementById('f'));
            out.push(JSON.stringify([...fd]));
            fd.append('file', new Blob(['zz']), 'z.bin');
            fd.set('a', '2');
            out.push(fd.get('a'), fd.getAll('a').length, fd.has('off'), fd.get('file').name, fd.get('file') instanceof File);
            const reader = new FileReader();
            reader.onload = () => out.push('reader:' + reader.result + ':' + reader.readyState);
            reader.readAsText(b);
            const url = new FileReader();
            url.addEventListener('loadend', () => out.push('dataurl:' + url.result));
            url.readAsDataURL(new Blob(['hi'], { type: 'text/plain' }));
            Promise.all([b.text(), s.text(), b.arrayBuffer(), f.bytes()]).then(([t, st, ab, by]) => {
              out.push('text:' + t, 'slice:' + st + ':' + s.type, 'buffer:' + ab.byteLength, 'bytes:' + by.length);
            });
            const clone = structuredClone(f);
            out.push('clone:' + (clone instanceof File) + ':' + clone.name + ':' + clone.size);
            </script></body>"#,
        );
        let out = eval(&document, "out.join('|')");
        assert!(
            out.starts_with(
                "12|text/plain|true|[object Blob]|true|name.txt|42|true|4|\
                 [[\"a\",\"1\"],[\"c\",\"on\"],[\"s\",\"y\"],[\"t\",\"line\"]]|2|1|false|z.bin|true"
            ),
            "{out}"
        );
        for expected in [
            "clone:true:name.txt:4",
            "reader:héllo world:2",
            "dataurl:data:text/plain;base64,aGk=",
            "text:héllo world",
            "slice:worl:x/y",
            "buffer:12",
            "bytes:4",
        ] {
            assert!(out.split('|').any(|x| x == expected), "{expected} in {out}");
        }
    }
}

/// QuickJS keeps a simpler copy, which knows neither of these errors nor of holes.
#[cfg(feature = "bmux_js")]
#[test]
fn values_are_copied_as_browsers_do_it() {
    const CASES: &str = r#"
         () => { const c = structuredClone(new RangeError("m", { cause: { a: 1 } })); return [c instanceof RangeError, c.message, c.cause.a, Object.keys(c)]; },
         () => { const c = structuredClone(new DOMException("m", "AbortError")); return [c instanceof DOMException, c.name, c.message, c.code]; },
         () => { const c = structuredClone([1, , 3]); return [c.length, 1 in c]; },
         () => { const c = structuredClone(Object.assign([1], { x: 2 })); return c.x; },
         () => { const b = new ArrayBuffer(8); const c = structuredClone([new Uint8Array(b, 2, 3), new Uint16Array(b)]); return [c[0].buffer === c[1].buffer, c[0].byteOffset, c[0].length]; },
         () => { const c = structuredClone([Object("s"), Object(1), Object(true), Object(2n)]); return c.map((x) => typeof x + typeof x.valueOf()); },
         () => { const r = /a/gi; r.lastIndex = 3; const c = structuredClone(r); return [c, c.lastIndex]; },
         () => structuredClone({ a: Symbol() }),
         () => structuredClone(Symbol()),
         () => structuredClone({ get a() { throw new RangeError("x"); } }),
         () => structuredClone(new WeakMap()),
         () => structuredClone(Promise.resolve()),
         () => structuredClone(new Proxy({}, {})),
         () => { let v = null; for (let i = 0; i < 50000; i++) v = [v]; let n = 0; for (let c = structuredClone(v); c; c = c[0]) n++; return n; },
         () => { const c = structuredClone(Object.create({ p: 1 }, { q: { value: 2, enumerable: true }, h: { value: 3 } })); return Object.getOwnPropertyNames(c); },
         () => { const c = structuredClone({ ["__proto__"]: 1 }); return Object.keys(c); },
         () => { const s = new Set(); s.add(s); const c = structuredClone(s); return c.has(c); },
    "#;
    for engine in engines() {
        let document = load(engine, "<body></body>");
        let found = eval(
            &document,
            &format!(
                "[{CASES}].map((make) => {{ try {{ return String(make()); }}
                    catch (error) {{ return `${{error.name}}:${{error instanceof DOMException}}`; }} }}).join('\\n')"
            ),
        );
        // What Node says, but for the value that is too deep for it.
        assert_eq!(
            found.lines().collect::<Vec<_>>(),
            [
                "true,m,1,",
                "true,AbortError,m,20",
                "3,false",
                "2",
                "true,2,3",
                "objectstring,objectnumber,objectboolean,objectbigint",
                "/a/gi,0",
                "DataCloneError:true",
                "DataCloneError:true",
                "RangeError:false",
                "DataCloneError:true",
                "DataCloneError:true",
                "DataCloneError:true",
                "50000",
                "q",
                "__proto__",
                "true",
            ]
        );
    }
}

#[test]
fn blob_urls_are_fetched_from_the_document_store_and_revoked() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><script>
            window.out = [];
            const url = URL.createObjectURL(new Blob(['{"ok":true}'], { type: 'application/json' }));
            out.push(url.startsWith('blob:https://site.test/'));
            fetch(url).then((r) => { out.push(r.status, r.headers.get('content-type')); return r.json(); })
              .then((j) => out.push('json:' + j.ok))
              .then(() => {
                const xhr = new XMLHttpRequest();
                xhr.open('GET', url, false);
                xhr.responseType = 'blob';
                xhr.send();
                out.push('xhr:' + xhr.status + ':' + (xhr.response instanceof Blob) + ':' + xhr.response.size);
                URL.revokeObjectURL(url);
                return fetch(url);
              })
              .then(() => out.push('fetched after revoke'), (e) => out.push('revoked:' + e.name));
            fetch('/data.txt').then((r) => r.blob()).then((b) => b.text()).then((t) => out.push('asset:' + t));
            </script></body>"#,
        );
        let out = eval(&document, "out.join('|')");
        // The asset fetch interleaves with the blob URL chain.
        assert_eq!(
            out.replace("asset:fetched text|", ""),
            "true|200|application/json|json:true|xhr:200:true:11|revoked:TypeError",
            "{out}"
        );
        assert!(out.contains("asset:fetched text"), "{out}");
    }
}

/// Answers every request with an empty 204 that CORS permits, and records it.
struct Recorder(Arc<Mutex<Vec<HttpRequest>>>);

impl BlockingTransport for Recorder {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        self.0.lock().unwrap().push(request.clone());
        let mut headers = HeaderList::new();
        headers.append("Access-Control-Allow-Origin", "https://site.test");
        headers.append("Access-Control-Allow-Credentials", "true");
        headers.append("Access-Control-Allow-Headers", "content-type");
        headers.append("Access-Control-Allow-Methods", "POST");
        Ok(HttpResponse::new(204, headers, Vec::new()))
    }
}

#[test]
fn send_beacon_queues_a_post_through_fetch() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Recorder(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let policy = PagePolicy {
            network: NetworkPolicy::Allow {
                hosts: ["beacon.test".to_string()].into(),
            },
            ..PagePolicy::default()
        };
        let document = load_with(
            engine,
            r#"<body><script>
            window.out = [];
            out.push(navigator.sendBeacon('https://beacon.test/rum', new Blob([JSON.stringify({ a: 1 })], { type: 'application/json' })));
            out.push(navigator.sendBeacon('https://beacon.test/text', 'plain'));
            out.push(navigator.sendBeacon('https://beacon.test/big', 'x'.repeat(70000)));
            try { navigator.sendBeacon('ftp://beacon.test/'); } catch (e) { out.push(e.name); }
            out.push(navigator.sendBeacon('https://denied.test/x', 'blocked by the page policy, silently'));
            </script></body>"#,
            policy,
        );
        assert_eq!(
            eval(&document, "out.join('|')"),
            "true|true|false|TypeError|true"
        );
        let requests = seen.lock().unwrap();
        let posts: Vec<&HttpRequest> = requests.iter().filter(|r| r.method == "POST").collect();
        assert_eq!(posts.len(), 2, "{requests:?}");
        assert_eq!(posts[0].url.as_str(), "https://beacon.test/rum");
        assert_eq!(posts[0].body.as_deref(), Some(&b"{\"a\":1}"[..]));
        assert_eq!(
            posts[0].headers.get("content-type").as_deref(),
            Some(&b"application/json"[..])
        );
        assert_eq!(posts[1].body.as_deref(), Some(&b"plain"[..]));
        assert!(
            !requests
                .iter()
                .any(|r| r.url.as_str().contains("denied.test")),
            "{requests:?}"
        );
        let console = document.take_console().unwrap();
        assert!(errors(&console).is_empty(), "{console:?}");
    }
}

#[test]
fn navigator_performance_visibility_and_crypto_are_spec_shaped() {
    for engine in engines() {
        let document = load(
            engine,
            r#"<body><script>
            window.out = [];
            window.states = [document.readyState];
            document.addEventListener('readystatechange', () => states.push(document.readyState));
            const n = navigator;
            out.push(typeof n.userAgent, n.language, n.languages.length > 0, n.onLine, typeof n.cookieEnabled, n.hardwareConcurrency >= 1, typeof n.platform);
            const t = performance.timing;
            out.push(t.navigationStart === performance.timeOrigin, t.loadEventEnd === 0, typeof performance.now());
            out.push(PerformanceObserver.supportedEntryTypes.join(','));
            window.observed = [];
            new PerformanceObserver((list, obs) => { for (const e of list.getEntries()) observed.push(e.entryType + ':' + e.name); }).observe({ entryTypes: ['mark', 'measure'] });
            new PerformanceObserver((list) => { for (const e of list.getEntries()) observed.push('buffered ' + e.entryType); }).observe({ type: 'navigation', buffered: true });
            performance.mark('a');
            performance.mark('b', { startTime: 5, detail: { x: 1 } });
            const m = performance.measure('a-b', 'a', 'b');
            out.push(m instanceof PerformanceMeasure, performance.getEntriesByName('b')[0].detail.x);
            out.push(performance.getEntriesByType('navigation')[0].type, document.children.length, document.firstElementChild === document.documentElement);
            const bytes = crypto.getRandomValues(new Uint8Array(8));
            out.push(bytes.length, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()));
            try { crypto.getRandomValues(new Float32Array(2)); } catch (e) { out.push(e.name); }
            try { crypto.getRandomValues(new Uint8Array(65537)); } catch (e) { out.push(e.name); }
            out.push(document.visibilityState, document.hidden);
            window.visibility = [];
            document.addEventListener('visibilitychange', () => visibility.push(document.visibilityState + ':' + document.hidden));
            </script></body>"#,
        );
        assert_eq!(
            eval(&document, "out.join('|')"),
            "string|en-US|true|true|boolean|true|string|true|true|number|mark,measure,navigation,paint,resource|\
             true|1|navigate|1|true|8|true|TypeMismatchError|QuotaExceededError|visible|false"
        );
        // Secure random bytes: wide integer arrays are filled across their whole buffer, and
        // draws differ (a 2^-128 chance of a false failure).
        assert_eq!(
            eval(
                &document,
                "const a = crypto.getRandomValues(new Uint32Array(4)), b = crypto.getRandomValues(new BigUint64Array(2)); \
                 [a.join() !== crypto.getRandomValues(new Uint32Array(4)).join(), b[0] !== 0n || b[1] !== 0n, \
                  crypto.randomUUID() !== crypto.randomUUID(), crypto.getRandomValues(new Uint8Array(0)).length].join()"
            ),
            "true,true,true,0"
        );
        assert_eq!(
            eval(&document, "states.join(',')"),
            "loading,interactive,complete"
        );
        let observed = eval(&document, "observed.join('|')");
        // Each delivery lists its entries by start time.
        assert!(
            observed.starts_with("mark:a|measure:a-b|mark:b"),
            "{observed}"
        );
        assert!(observed.contains("buffered navigation"), "{observed}");
        assert_eq!(
            eval(
                &document,
                "[performance.timing.loadEventEnd >= performance.timing.navigationStart, \
                 performance.timing.domContentLoadedEventStart > 0, \
                 performance.getEntriesByType('paint').map((e) => e.name).join(','), \
                 performance.getEntriesByType('navigation')[0].loadEventEnd >= 0].join('|')"
            ),
            "true|true|first-paint,first-contentful-paint|true"
        );
        document.set_hidden(true).unwrap();
        document.set_hidden(true).unwrap();
        document.set_hidden(false).unwrap();
        assert_eq!(
            eval(&document, "visibility.join('|')"),
            "hidden:true|visible:false"
        );
        eval(
            &document,
            "fetch('/data.txt').then(() => { window.resource = performance.getEntriesByType('resource').map((e) => e.initiatorType + ' ' + e.name).join(); }); 1",
        );
        settle(&document);
        assert_eq!(
            eval(&document, "resource"),
            "fetch https://site.test/data.txt"
        );
    }
}

/// A HyperChad-style router: link clicks are intercepted, the page is fetched, the history
/// pushed, the whole document swapped, and a `swapDom` event dispatched with a throwing
/// third-party listener among its listeners.
const ROUTER: &str = r#"<!doctype html><html><head><title>Home</title></head><body>
<nav><a id="go" href="/docs/next">Next page</a></nav><main id="main">home</main>
<script>
window.log = [];
document.addEventListener('swapDom', () => { throw new ReferenceError('Missing is not defined'); });
document.addEventListener('swapDom', (e) => log.push('second listener saw ' + e.detail.url));
window.addEventListener('error', (e) => log.push('error event: ' + e.message));
document.addEventListener('click', (e) => {
  const a = e.target.closest && e.target.closest('a');
  if (!a) return;
  const href = a.getAttribute('href');
  if (!href || href[0] !== '/') return;
  e.preventDefault();
  fetch(href).then((r) => r.text()).then((html) => {
    history.pushState({}, '', href);
    document.documentElement.innerHTML = html;
    const ok = document.dispatchEvent(new CustomEvent('swapDom', { detail: { url: href } }));
    log.push('dispatch returned ' + ok);
  }).catch((err) => log.push('failed ' + err));
}, true);
</script></body></html>"#;

#[test]
fn a_fetch_and_swap_router_survives_a_throwing_listener() {
    for engine in engines() {
        let document = load(engine, ROUTER);
        let outcome = document
            .dispatch(InputEvent::Click {
                point: cell_of(&document, "go"),
            })
            .unwrap();
        assert!(
            !outcome
                .activations
                .iter()
                .any(|a| matches!(a, Activation::Link { .. })),
            "the router prevented the link's default: {outcome:?}"
        );
        settle(&document);
        assert_eq!(
            eval(&document, "document.getElementById('main').textContent"),
            "next page"
        );
        assert_eq!(eval(&document, "document.title"), "Next");
        assert_eq!(
            eval(&document, "typeof window.swappedScriptRan"),
            "undefined",
            "scripts from innerHTML never run"
        );
        assert_eq!(
            eval(&document, "location.href"),
            "https://site.test/docs/next"
        );
        assert_eq!(document.location().unwrap(), "https://site.test/docs/next");
        assert_eq!(
            eval(&document, "log.join('|')"),
            "error event: ReferenceError: Missing is not defined|second listener saw /docs/next|dispatch returned true"
        );
        let console = document.take_console().unwrap();
        let errors = errors(&console);
        assert_eq!(errors.len(), 1, "{console:?}");
        assert!(
            errors[0].starts_with("Uncaught ReferenceError: Missing is not defined"),
            "{errors:?}"
        );
        let _ = document.layout(Viewport::new(60, 12));
        assert!(document.find("next page").unwrap().len() == 1);
    }
}

/// The page shape bmux.dev serves: HyperChad's runtime, `/`-relative links, and an
/// analytics script that wraps `history.pushState` to send a beacon with a `Blob` body and
/// reads `performance.timing`.
const HYPERCHAD_PAGE: &str = r#"<!doctype html><html><head><title>Docs</title>
<script src="/js/hyperchad.min.js"></script>
<script>
window.navigationStart = performance.timing.navigationStart;
const push = history.pushState;
history.pushState = function () {
  const result = push.apply(this, arguments);
  navigator.sendBeacon('https://beacon.test/rum', new Blob([JSON.stringify({ url: location.href })], { type: 'application/json' }));
  return result;
};
</script></head><body><nav><a id="go" href="/docs/next">Next page</a></nav><main id="main">docs home</main></body></html>"#;

#[test]
fn the_hyperchad_runtime_navigates_by_fetch_and_swap() {
    for engine in engines() {
        let document = load(engine, HYPERCHAD_PAGE);
        assert_eq!(eval(&document, "typeof window.navigate"), "function");
        assert_eq!(
            eval(&document, "navigationStart === performance.timeOrigin"),
            "true"
        );
        let load_console = document.take_console().unwrap();
        assert!(errors(&load_console).is_empty(), "{load_console:?}");
        let outcome = document
            .dispatch(InputEvent::Click {
                point: cell_of(&document, "go"),
            })
            .unwrap();
        assert!(
            !outcome
                .activations
                .iter()
                .any(|a| matches!(a, Activation::Link { .. })),
            "HyperChad handles the link: {outcome:?}"
        );
        settle(&document);
        assert_eq!(
            eval(&document, "document.getElementById('main').textContent"),
            "next page"
        );
        assert_eq!(document.location().unwrap(), "https://site.test/docs/next");
        let console = document.take_console().unwrap();
        assert!(errors(&console).is_empty(), "{console:?}");
        // And back again through the swapped document's own link.
        let _ = document.layout(Viewport::new(60, 12));
        document
            .dispatch(InputEvent::Click {
                point: cell_of(&document, "back"),
            })
            .unwrap();
        settle(&document);
        assert_eq!(document.location().unwrap(), "https://site.test/docs");
    }
}
