//! Documents whose stylesheets, scripts and images load beside the page
//! (`NetworkHooks::spawn`): what is shown and run while some of them are not there.

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use bmux_html::fetch::blocking::block_on;
use bmux_html::fetch::body::BoxFuture;
use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::transport::StreamingTransport;
use bmux_html::fetch::{
    BlockingTransport, HttpRequest, HttpResponse, NetworkError, NetworkErrorKind, Url,
};
use bmux_html::models::{Dirty, LayoutSnapshot, NetworkPolicy, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{Document, DocumentResponse, HtmlEngine, NetworkHooks};

const BASE: &str = "https://page.test/";

#[derive(Default)]
struct State {
    files: BTreeMap<String, String>,
    /// What does not come until it is released.
    held: BTreeSet<String>,
    wakers: Vec<Waker>,
    requests: Vec<String>,
    /// Those that say which page they are for.
    referred: Vec<String>,
    /// Those that the page waited for.
    blocking: Vec<String>,
    /// What each says about how urgent it is.
    urgencies: BTreeMap<String, String>,
    /// The servers to connect to ahead of requests.
    connected: Vec<String>,
    open: usize,
    most_open: usize,
    is_cacheable: bool,
}

/// A site that answers when the test says so.
#[derive(Clone, Default)]
struct Site(Arc<Mutex<State>>);

fn respond(state: &State, url: &str) -> Result<HttpResponse, NetworkError> {
    let path = url.strip_prefix(BASE).unwrap_or(url);
    let body = state
        .files
        .get(path)
        .ok_or_else(|| NetworkError::new(NetworkErrorKind::Transport, format!("no {path}")))?;
    let mut headers = HeaderList::new();
    headers.append("Access-Control-Allow-Origin", "*");
    headers.append(
        "Content-Type",
        match path.rsplit('.').next() {
            Some("js") => "text/javascript",
            Some("css") => "text/css",
            Some("svg") => "image/svg+xml",
            _ => "text/plain",
        },
    );
    if state.is_cacheable {
        headers.append("Cache-Control", "max-age=3600");
    }
    Ok(HttpResponse::new(200, headers, body.clone().into_bytes()))
}

impl Site {
    fn new(files: &[(&str, &str)], held: &[&str]) -> Self {
        Self(Arc::new(Mutex::new(State {
            files: files
                .iter()
                .map(|(path, body)| ((*path).to_string(), (*body).to_string()))
                .collect(),
            held: held.iter().map(ToString::to_string).collect(),
            ..State::default()
        })))
    }

    fn release(&self, path: &str) {
        let mut state = self.0.lock().unwrap();
        assert!(state.held.remove(path), "{path} is not held");
        for waker in state.wakers.drain(..) {
            waker.wake();
        }
    }

    fn requests(&self) -> Vec<String> {
        let mut requests = self.0.lock().unwrap().requests.clone();
        requests.sort();
        requests
    }

    fn blocking(&self) -> Vec<String> {
        self.0.lock().unwrap().blocking.clone()
    }

    fn note(&self, request: &HttpRequest) -> String {
        let url = request.url.as_str().to_string();
        let path = url.strip_prefix(BASE).unwrap_or(&url).to_string();
        let mut state = self.0.lock().unwrap();
        state.requests.push(path.clone());
        if request.headers.get("referer").is_some() {
            state.referred.push(path.clone());
        }
        if let Some(urgency) = request.headers.get("priority") {
            let urgency = String::from_utf8(urgency).unwrap();
            state.urgencies.insert(path.clone(), urgency);
        }
        drop(state);
        path
    }
}

impl StreamingTransport for Site {
    fn open(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, NetworkError>> {
        let site = self.clone();
        let path = self.note(&request);
        {
            let mut state = self.0.lock().unwrap();
            state.open += 1;
            state.most_open = state.most_open.max(state.open);
        }
        Box::pin(poll_fn(move |cx| {
            let mut state = site.0.lock().unwrap();
            if state.held.contains(&path) {
                state.wakers.push(cx.waker().clone());
                return Poll::Pending;
            }
            state.open -= 1;
            Poll::Ready(respond(&state, request.url.as_str()))
        }))
    }

    fn preconnect(&self, url: &Url) {
        let mut state = self.0.lock().unwrap();
        state.connected.push(url.as_str().to_string());
    }
}

impl BlockingTransport for Site {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let path = self.note(&request);
        self.0.lock().unwrap().blocking.push(path);
        let state = self.0.lock().unwrap();
        respond(&state, request.url.as_str())
    }
}

fn engine(site: &Site, ahead: bool) -> HtmlEngine {
    engine_with(site, ahead, |_| {})
}

fn engine_with(site: &Site, ahead: bool, change: impl FnOnce(&mut NetworkHooks)) -> HtmlEngine {
    let mut hooks = NetworkHooks {
        transport: Some(Arc::new(site.clone())),
        streaming: Some(Arc::new(site.clone())),
        spawn: ahead.then(|| {
            Arc::new(|task: bmux_html::Task| {
                std::thread::spawn(move || block_on(task));
            }) as bmux_html::Spawn
        }),
        ..NetworkHooks::default()
    };
    change(&mut hooks);
    HtmlEngine::native().with_network(hooks)
}

fn policy() -> PagePolicy {
    PagePolicy {
        script: ScriptPolicy::On,
        network: NetworkPolicy::Allow {
            hosts: BTreeSet::new(),
        },
        ..PagePolicy::default()
    }
}

fn load(site: &Site, source: &str, ahead: bool, headers: &[(&str, &str)]) -> Document {
    let headers = headers
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let response = DocumentResponse::new(200, headers);
    engine(site, ahead)
        .load_response(source, Some(BASE), policy(), &response)
        .unwrap()
}

const VIEW: Viewport = Viewport::new(40, 10);

fn text(document: &Document) -> String {
    plain(&document.layout(VIEW))
}

/// The words shown, in order.
fn plain(snapshot: &LayoutSnapshot) -> String {
    let mut runs: Vec<_> = snapshot.runs.iter().collect();
    runs.sort_by_key(|run| (run.origin.row, run.origin.col));
    let words: Vec<&str> = runs.iter().map(|run| run.text.trim()).collect();
    words.join(" ").trim().to_string()
}

/// Goes on until nothing of the page is loading (or `done`).
fn settle(document: &Document, done: impl Fn(&Document) -> bool) {
    let started = Instant::now();
    let mut now = Duration::ZERO;
    while !done(document) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "does not settle: {} {:?}",
            log(document),
            document.take_console()
        );
        std::thread::sleep(Duration::from_millis(2));
        now += Duration::from_millis(2);
        if document.tick(now).unwrap() != Dirty::CLEAN {
            let _ = document.layout(VIEW);
        }
    }
}

fn is_quiet(document: &Document) -> bool {
    !document.is_receiving().unwrap() && document.next_wake().unwrap().is_none()
}

fn log(document: &Document) -> String {
    document.evaluate("(window.out || []).join(' ')").unwrap()
}

const LOG: &str = "<script>window.out=[];log=(x)=>out.push(x);\
    for (const [t,n] of [[document,'readystatechange'],[document,'DOMContentLoaded'],[window,'load']])\
    t.addEventListener(n,()=>log(n==='readystatechange'?document.readyState:n));</script>";

#[test]
fn the_document_is_shown_before_its_scripts_come() {
    let site = Site::new(
        &[(
            "a.js",
            "document.querySelector('p').textContent = 'changed'; log('a')",
        )],
        &["a.js"],
    );
    let document = load(
        &site,
        &format!("{LOG}<p>content</p><script defer src=a.js></script>"),
        true,
        &[],
    );
    let started = Instant::now();
    assert_eq!(text(&document), "content");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(document.is_loading().unwrap());
    assert_eq!(log(&document), "interactive");
    // Nothing is due until something comes.
    document.tick(Duration::from_millis(1)).unwrap();
    text(&document);
    assert_eq!(document.next_wake().unwrap(), None);
    site.release("a.js");
    settle(&document, is_quiet);
    assert_eq!(text(&document), "changed");
    assert_eq!(
        log(&document),
        "interactive a DOMContentLoaded complete load"
    );
    assert!(site.blocking().is_empty());
}

#[test]
fn a_quick_page_runs_like_one_that_waits_for_each_script() {
    let files = [
        ("one.js", "log('one:' + document.currentScript.id)"),
        ("defer.js", "log('defer')"),
        ("async.js", "log('async')"),
        (
            "mod.js",
            "import {b} from './b.js'; import 'bare'; log('mod' + b)",
        ),
        ("b.js", "import './c.js'; log('b'); export const b = 1;"),
        ("c.js", "import './b.js'; log('c')"),
        ("bare.js", "log('bare')"),
        (
            "head.js",
            "log('head' + document.querySelectorAll('p').length)",
        ),
        ("site.css", "p { display: none }"),
    ];
    let source = format!(
        "<link rel=stylesheet href=site.css>{LOG}<script src=head.js></script>\
         <script type=module src=mod.js></script><script defer src=defer.js></script>\
         <p>hidden</p><script id=x src=one.js></script>\
         <script>document.write('<b>written</b>'); log('inline' + document.querySelectorAll('b').length)</script>\
         <script async src=async.js></script>\
         <script type=importmap>{{\"imports\":{{\"bare\":\"./bare.js\"}}}}</script>\
         <script type=module>import './b.js'; log('inline module')</script><i>end</i>"
    );
    let results = [false, true].map(|ahead| {
        let site = Site::new(&files, &[]);
        let document = load(&site, &source, ahead, &[]);
        text(&document);
        settle(&document, is_quiet);
        assert_eq!(site.blocking().is_empty(), ahead, "{:?}", site.blocking());
        (log(&document), text(&document), site.requests())
    });
    assert!(results[0].0.contains("head0 one:x"), "{}", results[0].0);
    assert_eq!(results[0].1, "written end");
    // (Without an order of their own, `async` scripts may come at any time.)
    let without = |log: &str| log.replace("async ", "");
    assert_eq!(without(&results[0].0), without(&results[1].0));
    assert_eq!(results[0].1, results[1].1);
    assert_eq!(results[0].2, results[1].2);
}

#[test]
fn modules_load_at_the_same_time_and_once() {
    let mut files = vec![("entry.js".to_string(), String::new())];
    for index in 0..12 {
        files[0].1.push_str(&format!("import './m{index}.js';"));
        files.push((
            format!("m{index}.js"),
            format!("import './shared.js'; log({index})"),
        ));
    }
    files.push(("shared.js".to_string(), "log('shared')".to_string()));
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (&**a, &**b)).collect();
    let held: Vec<String> = (0..12).map(|index| format!("m{index}.js")).collect();
    let site = Site::new(&files, &held.iter().map(|path| &**path).collect::<Vec<_>>());
    let document = load(
        &site,
        &format!("{LOG}<p>x</p><script type=module src=entry.js></script>"),
        true,
        &[],
    );
    assert_eq!(text(&document), "x");
    assert_eq!(site.0.lock().unwrap().most_open, 12);
    for path in &held {
        site.release(path);
    }
    settle(&document, is_quiet);
    assert!(log(&document).starts_with("interactive shared 0 1 2 3"));
    assert_eq!(site.requests().len(), 14);
    assert!(site.blocking().is_empty());
}

#[test]
fn a_slow_stylesheet_does_not_hold_the_page_for_ever() {
    let site = Site::new(
        &[
            ("slow.css", "@import 'more.css'; p { display: none }"),
            ("more.css", "i { display: none }"),
            (
                "a.js",
                "log(getComputedStyle(document.querySelector('p')).display)",
            ),
        ],
        &["slow.css"],
    );
    let document = load(
        &site,
        &format!(
            "<link rel=stylesheet href=slow.css>{LOG}<p>first</p><i>second</i><b>third</b>\
             <script src=a.js></script>"
        ),
        true,
        &[],
    );
    let started = Instant::now();
    let shown = text(&document);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(document.is_loading().unwrap());
    // Inline scripts wait for the styles, too, and the parser for them.
    assert_eq!(shown, "");
    site.release("slow.css");
    settle(&document, is_quiet);
    assert_eq!(text(&document), "third");
    assert!(log(&document).starts_with("none"), "{}", log(&document));
    assert!(site.blocking().is_empty());
}

#[test]
fn without_scripts_a_page_is_shown_unstyled_when_its_stylesheet_is_slow() {
    let site = Site::new(&[("slow.css", "p { display: none }")], &["slow.css"]);
    let document = load(
        &site,
        "<link rel=stylesheet href=slow.css><p>first</p><b>second</b>",
        true,
        &[],
    );
    assert_eq!(text(&document), "first second");
    site.release("slow.css");
    settle(&document, is_quiet);
    assert_eq!(text(&document), "second");
}

#[test]
fn what_comes_before_a_blocking_script_is_shown() {
    let site = Site::new(
        &[(
            "a.js",
            "log(document.querySelectorAll('p').length); document.write('<p>written</p>')",
        )],
        &["a.js"],
    );
    let document = load(
        &site,
        &format!("{LOG}<p>before</p><script src=a.js></script><p>after</p>"),
        true,
        &[],
    );
    assert_eq!(text(&document), "before");
    // Layouts and ticks meanwhile do not parse past the script.
    document.tick(Duration::from_millis(1)).unwrap();
    assert_eq!(text(&document), "before");
    site.release("a.js");
    settle(&document, is_quiet);
    assert_eq!(
        document.evaluate("document.body.textContent").unwrap(),
        "beforewrittenafter"
    );
    assert_eq!(text(&document), "before written after");
    assert!(log(&document).starts_with("1 "), "{}", log(&document));
}

/// An import map applies at once: the parser does not wait there for stylesheets, as it does at
/// a classic script that could ask for styles.
#[test]
fn an_import_map_does_not_wait_for_stylesheets() {
    let site = Site::new(
        &[
            ("slow.css", "p { color: red }"),
            ("mapped.js", "export default 'mapped'"),
        ],
        &["slow.css"],
    );
    let document = load(
        &site,
        r#"<script type="importmap">{"imports": {"name": "./mapped.js"}}</script>
           <link rel=stylesheet href=slow.css><p>shown</p><p id=p>-</p>
           <script type=module>
             import name from 'name';
             document.getElementById('p').textContent = name;
           </script>"#,
        true,
        &[],
    );
    assert_eq!(text(&document), "shown -");
    site.release("slow.css");
    settle(&document, |document| text(document) == "shown mapped");
    assert_eq!(log(&document), "");
}

/// (`import()` waits with `bmux_js` only: QuickJS needs the source of a module at once.)
#[test]
fn inserted_scripts_and_imports_wait_beside_the_page() {
    let imports_wait = cfg!(feature = "bmux_js");
    let site = Site::new(
        &[
            ("a.js", "log('a')"),
            ("b.js", "log('b')"),
            ("c.js", "log('c')"),
            ("lazy.js", "import './dep.js'; export const v = 'lazy'"),
            ("dep.js", "log('dep')"),
        ],
        &["a.js", "dep.js"],
    );
    let document = load(
        &site,
        &format!(
            "{LOG}<p>x</p><script>\
             const add = (src, ordered) => {{ const s = document.createElement('script'); s.src = src;\
               if (ordered) s.async = false; s.onload = () => log('loaded ' + src);\
               s.onerror = () => log('failed ' + src); document.head.append(s); }};\
             add('a.js', true); add('b.js', true); add('c.js'); add('none.js');\
             import('./lazy.js').then((m) => log(m.v)); import('./none.js').catch((e) => log(e.name));\
             log('after')</script>"
        ),
        true,
        &[],
    );
    assert_eq!(text(&document), "x");
    settle(&document, |document| {
        let log = log(document);
        log.contains("loaded c.js") && log.contains("TypeError") && log.contains("failed none.js")
    });
    let so_far = log(&document);
    assert!(so_far.starts_with("after"), "{so_far}");
    for word in ["loaded a.js", "loaded b.js", "complete"] {
        assert!(!so_far.contains(word), "{word} in {so_far}");
    }
    for word in ["dep", "lazy"] {
        assert_eq!(so_far.contains(word), !imports_wait, "{word} in {so_far}");
    }
    assert!(document.is_loading().unwrap());
    site.release("dep.js");
    if imports_wait {
        settle(&document, |document| log(document).ends_with("dep lazy"));
    }
    site.release("a.js");
    settle(&document, is_quiet);
    let end = log(&document);
    let place = |word: &str| end.find(word).unwrap_or_else(|| panic!("{word} in {end}"));
    assert!(place(" a ") < place(" b "), "{end}");
    assert!(place(" b ") < place("complete"), "{end}");
    let waited_for: &[&str] = if imports_wait {
        &[]
    } else {
        &["lazy.js", "dep.js"]
    };
    assert_eq!(site.blocking(), waited_for);
}

#[test]
fn images_take_their_place_when_they_come() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='64'></svg>";
    let site = Site::new(&[("a.svg", svg)], &["a.svg"]);
    let document = load(&site, "<img src=a.svg alt=picture><p>below</p>", true, &[]);
    let before = document.layout(VIEW);
    assert_eq!(plain(&before), "below");
    assert!(!document.is_loading().unwrap() && document.is_receiving().unwrap());
    site.release("a.svg");
    settle(&document, is_quiet);
    let after = document.layout(VIEW);
    assert!(after.runs[0].origin.row > before.runs[0].origin.row);
    assert_eq!(site.requests(), ["a.svg"]);
}

#[test]
fn policies_hold_for_what_loads_ahead() {
    let site = Site::new(
        &[("a.js", "log('a')"), ("b.js", "log('b')"), ("x.css", "p{}")],
        &[],
    );
    let source = format!(
        "<meta http-equiv=Content-Security-Policy content=\"style-src 'none'\">{LOG}\
         <script>addEventListener('securitypolicyviolation',(e)=>log(e.blockedURI+e.effectiveDirective));</script>\
         <link rel=stylesheet href=x.css><p>x</p><script src=a.js></script><script src=b.js></script>"
    );
    // Violations are reported as often as without.
    let logs = [false, true].map(|ahead| {
        let document = load(
            &site,
            &source,
            ahead,
            &[(
                "Content-Security-Policy",
                "script-src 'unsafe-inline' https://page.test/a.js",
            )],
        );
        text(&document);
        settle(&document, is_quiet);
        let mut words: Vec<String> = log(&document).split(' ').map(str::to_string).collect();
        words.sort();
        words
    });
    assert_eq!(logs[0], logs[1]);
    assert!(logs[0].contains(&"a".to_string()), "{logs:?}");
    assert!(!site.requests().contains(&"b.js".to_string()));
}

#[test]
fn a_closed_document_gives_up_its_loads() {
    let site = Site::new(&[("a.js", "")], &["a.js"]);
    let document = load(&site, "<p>x</p><script async src=a.js></script>", true, &[]);
    text(&document);
    let held = Arc::strong_count(&site.0);
    document.close().unwrap();
    let started = Instant::now();
    while Arc::strong_count(&site.0) + 1 >= held {
        assert!(started.elapsed() < Duration::from_secs(5), "still loads");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What a source asks for loads while the rest of it still comes, once, wherever the pieces
/// are cut.
#[test]
fn a_source_that_still_comes_loads_what_it_asks_for() {
    let source = format!(
        "{LOG}<link rel=stylesheet href=a.css><script src=a.js></script><p>text</p>\
         <script type=module>import './m.js'</script>"
    );
    let files = [
        ("a.css", "p{margin-left:3ch}"),
        ("a.js", "log('a')"),
        ("m.js", "log('m')"),
    ];
    let whole = Site::new(&files, &[]);
    let expected = load(&whole, &source, true, &[]);
    text(&expected);
    settle(&expected, is_quiet);
    for size in [1, 7, 1000] {
        let site = Site::new(&files, &[]);
        let mut early = engine(&site, true)
            .begin_response(Some(BASE), policy(), &DocumentResponse::default())
            .unwrap();
        let pieces: Vec<char> = source.chars().collect();
        for piece in pieces.chunks(size) {
            early.source_came(&piece.iter().collect::<String>());
        }
        let started = Instant::now();
        while site.requests().len() < files.len() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                site.requests()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let document = early.load(&source).unwrap();
        text(&document);
        settle(&document, is_quiet);
        assert_eq!(text(&document), text(&expected));
        assert_eq!(log(&document), log(&expected));
        assert_eq!(site.requests(), ["a.css", "a.js", "m.js"]);
        assert_eq!(site.blocking(), Vec::<String>::new());
    }
}

/// Documents that share a cache load what they have in common once per site.
#[test]
fn a_page_uses_what_pages_of_its_site_loaded() {
    const PAGE: &str = "<link rel=stylesheet href=/a.css><p id=p>-</p>\
        <script src=/a.js></script>";
    let cache = bmux_html::fetch::SharedCache::new(1 << 20);
    let open = |base: &str| {
        let site = Site::new(
            &[
                ("a.css", "p { margin: 0 }"),
                ("a.js", "document.getElementById('p').textContent = 'ran'"),
            ],
            &[],
        );
        site.0.lock().unwrap().is_cacheable = true;
        let files = site.0.lock().unwrap().files.clone();
        // (The same files on each site.)
        for (path, body) in files {
            let url = format!("{}{path}", base);
            site.0.lock().unwrap().files.insert(url, body);
        }
        let engine = engine_with(&site, true, |hooks| {
            hooks.config = Some(bmux_html::fetch::FetchConfig {
                shared_cache: Some(cache.clone()),
                ..Default::default()
            });
        });
        let document = engine
            .load_response(
                PAGE,
                Some(&format!("{base}some/page")),
                policy(),
                &DocumentResponse::new(200, Vec::new()),
            )
            .unwrap();
        settle(&document, |document| text(document) == "ran");
        site.requests().len()
    };
    assert_eq!(open(BASE), 2);
    assert_eq!(open(BASE), 0);
    assert_eq!(open("https://sub.page.test/"), 2, "other URLs");
    assert_eq!(open("https://other.test/"), 2);
}

/// A page whose scripts wait, write, defer and look at what is parsed so far.
const BUSY: &str = "<title>t</title><script>document.write('<p>written'); \
    log(document.body ? 'body' : 'none')</script></p>\
    <link rel=stylesheet href=a.css><p id=one>caf\u{e9} &amp; more</p>\
    <script src=block.js></script><p id=two>two</p><script defer src=defer.js></script>\
    <template><p>unseen</template><script type=module>log('module')</script>\
    <script>log(document.querySelectorAll('p').length)</script><textarea>area</textarea>\
    <p>the end</p>";

fn busy_site() -> Site {
    Site::new(
        &[
            ("a.css", "#one { display: none }"),
            (
                "block.js",
                "log(!!document.querySelector('#one') + '-' + !!document.querySelector('#two'));\
                 document.write('<p>from block<\\/p>')",
            ),
            (
                "defer.js",
                "log('defer ' + document.querySelectorAll('p').length)",
            ),
        ],
        &[],
    )
}

/// Wherever the source is cut, the page is the one it is in one piece.
#[test]
fn a_page_in_pieces_is_the_same_page() {
    let source = format!("{LOG}{BUSY}");
    let whole = load(&busy_site(), &source, true, &[]);
    settle(&whole, is_quiet);
    let chars: Vec<char> = source.chars().collect();
    for size in [1, 7, 64, 150, 400] {
        let site = busy_site();
        let mut early = engine(&site, true)
            .begin_response(Some(BASE), policy(), &DocumentResponse::default())
            .unwrap();
        let mut document = None;
        for (at, piece) in chars.chunks(size).enumerate() {
            early.source_came(&piece.iter().collect::<String>());
            if document.is_none() && early.has_content() {
                document = early.open().map(|page| page.load().unwrap());
                assert!(early.open().is_none());
            }
            if let Some(document) = &document
                && at % 5 == 0
            {
                assert!(document.is_unfinished().unwrap());
                let _ = document.tick(Duration::ZERO);
                let _ = document.layout(VIEW);
            }
        }
        drop(early);
        let document = document.expect("it has content");
        settle(&document, is_quiet);
        assert_eq!(log(&document), log(&whole), "in pieces of {size}");
        assert_eq!(text(&document), text(&whole), "in pieces of {size}");
        assert_eq!(site.requests(), busy_site_requests());
    }
}

fn busy_site_requests() -> Vec<String> {
    ["a.css", "block.js", "defer.js"].map(String::from).to_vec()
}

#[test]
fn an_open_page_without_scripts_shows_what_came() {
    let site = Site::new(&[], &[]);
    let policy = PagePolicy {
        script: ScriptPolicy::Off,
        ..policy()
    };
    let mut early = engine(&site, true)
        .begin_response(Some(BASE), policy, &DocumentResponse::default())
        .unwrap();
    early.source_came("<title>only a title</title><style>p { color: red }</style>");
    assert!(!early.has_content());
    early.source_came("<body><script>text</script>  <p>one</p>");
    assert!(early.has_content());
    let document = early.open().unwrap().load().unwrap();
    assert_eq!(text(&document), "one");
    assert!(document.is_unfinished().unwrap());
    // Nothing is due before more comes.
    assert_eq!(document.tick(Duration::ZERO).unwrap(), Dirty::CLEAN);
    assert_eq!(document.next_wake().unwrap(), None);
    early.source_came("<p>two</p>");
    assert_eq!(document.next_wake().unwrap(), Some(Duration::ZERO));
    assert_eq!(document.tick(Duration::ZERO).unwrap(), Dirty::LAYOUT);
    assert_eq!(text(&document), "one two");
    drop(early);
    let _ = document.tick(Duration::ZERO);
    assert!(!document.is_unfinished().unwrap());
    assert_eq!(text(&document), "one two");
}

/// Pages say what they will need in `<link>` elements and in their `Link` response field. All of
/// it is asked for at once, and the server hears what is most urgent.
#[test]
fn hints_are_taken_and_requests_say_how_urgent_they_are() {
    let names = ["a.css", "b.css", "c.css", "d.css", "a.js", "b.js", "a.svg"];
    let files = names.map(|name| (name, ""));
    let site = Site::new(&files, &names);
    let link = "</a.css>; rel=preload; as=style, <https://cdn.test>; rel=preconnect";
    let response = DocumentResponse::new(200, vec![("Link".to_string(), link.to_string())]);
    let mut early = engine(&site, true)
        .begin_response(Some(BASE), policy(), &response)
        .unwrap();
    let asked_for = |count: usize| {
        let started = Instant::now();
        while site.requests().len() < count && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        site.requests()
    };
    assert_eq!(asked_for(1), ["a.css"]);
    early.source_came(
        "<link rel=stylesheet href=a.css><link rel=stylesheet href=b.css>\
         <link rel=stylesheet href=c.css><link rel=preload as=style href=d.css>\
         <link rel=preload as=style href=print.css media=print><link rel=preload as=font href=f>\
         <link rel=preconnect href=https://cdn.test><link rel=preconnect href=//img.test>\
         <link rel=preconnect href=data:,>\
         <script src=a.js></script><link rel=preload as=script href=b.js></head><img src=a.svg>",
    );
    // Many stylesheets do not hold scripts up. (The image waits.)
    let expected = ["a.css", "a.js", "b.css", "b.js", "c.css", "d.css"];
    assert_eq!(asked_for(expected.len()), expected);
    for name in names {
        site.release(name);
    }
    assert_eq!(asked_for(names.len()).len(), names.len());
    let state = site.0.lock().unwrap();
    assert_eq!(state.connected, ["https://cdn.test/", "https://img.test/"]);
    assert_eq!(state.urgencies["a.css"], "u=0");
    assert_eq!(state.urgencies["a.js"], "u=1");
    assert_eq!(state.urgencies["a.svg"], "u=3, i");
}

/// A server with a busy connection sends what the page waits for before the rest.
#[test]
fn requests_say_what_can_wait() {
    let names = [
        "sync.js",
        "defer.js",
        "async.js",
        "urgent.js",
        "m.js",
        "low.js",
        "dep.js",
        "high.svg",
        "lazy.svg",
        "added.js",
    ];
    let site = Site::new(
        &[
            (
                "sync.js",
                "const s = document.createElement('script'); s.src = 'added.js'; \
                 document.head.append(s)",
            ),
            ("defer.js", ""),
            ("async.js", ""),
            ("urgent.js", ""),
            ("m.js", ""),
            ("low.js", "import './dep.js'"),
            ("dep.js", ""),
            ("high.svg", ""),
            ("lazy.svg", ""),
            ("added.js", ""),
        ],
        &[],
    );
    let source = "<script src=sync.js></script><script defer src=defer.js></script>\
        <script async src=async.js></script>\
        <script async fetchpriority=high src=urgent.js></script>\
        <script type=module src=m.js></script>\
        <link rel=modulepreload fetchpriority=low href=low.js>\
        <img fetchpriority=high src=high.svg><img loading=lazy src=lazy.svg>";
    let page = load(&site, source, true, &[]);
    let _ = page.layout(VIEW);
    let started = Instant::now();
    while site.requests().len() < names.len() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let state = site.0.lock().unwrap();
    let said = names.map(|name| state.urgencies.get(name).map_or("none", String::as_str));
    assert_eq!(
        said,
        [
            "u=1", "u=1", "u=3", "u=1", "u=1", "u=3", "u=3", "u=1, i", "u=4, i", "u=3"
        ]
    );
}

/// Images do not wait for every script once the stylesheets are here, but only some load then.
#[test]
fn some_images_load_next_to_scripts() {
    const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='30' height='20'/>";
    let scripts = ["a.js", "b.js", "c.js"];
    let images: Vec<String> = (0..12).map(|i| format!("{i}.svg")).collect();
    let mut files = vec![("a.css", "")];
    files.extend(scripts.map(|name| (name, "")));
    files.extend(images.iter().map(|name| (name.as_str(), SVG)));
    let site = Site::new(&files, &["a.css", "a.js", "b.js", "c.js"]);
    let mut source = "<link rel=stylesheet href=a.css>".to_string();
    for name in scripts {
        source += &format!("<script async src={name}></script>");
    }
    for name in &images {
        source += &format!("<img src={name}>");
    }
    let document = load(&site, &source, true, &[]);
    let images_after = |least: usize| {
        let count = || {
            let asked = site.requests();
            asked.iter().filter(|name| name.ends_with(".svg")).count()
        };
        let started = Instant::now();
        while count() < least && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        // (Any more would come right after.)
        std::thread::sleep(Duration::from_millis(20));
        count()
    };
    assert_eq!(images_after(0), 0, "the stylesheet comes first");
    site.release("a.css");
    let meanwhile = images_after(8);
    assert!(meanwhile >= 8, "{meanwhile}");
    for name in scripts {
        site.release(name);
    }
    assert_eq!(images_after(12), 12);
    settle(&document, |document| {
        let _ = document.layout(VIEW);
        is_quiet(document) && !document.is_loading().unwrap()
    });
}

/// Images that can wait load when they are near the view, and the others when nothing else does.
#[test]
fn lazy_images_far_from_the_view_load_after_the_rest() {
    const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='30' height='20'/>";
    let site = Site::new(
        &[("near.svg", SVG), ("far.svg", SVG), ("a.js", "log('a')")],
        &["a.js"],
    );
    let source = format!(
        "{LOG}<img loading=lazy src=near.svg><div style='height:5000px'></div>\
         <img id=far loading=lazy src=far.svg><script async src=a.js></script>"
    );
    let document = load(&site, &source, true, &[]);
    let _ = document.layout(VIEW);
    let asked_for = |names: &[&str]| {
        let started = Instant::now();
        while site.requests() != names {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                site.requests()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    asked_for(&["a.js", "near.svg"]);
    document.tick(Duration::from_millis(1)).unwrap();
    let _ = document.layout(VIEW);
    std::thread::sleep(Duration::from_millis(20));
    asked_for(&["a.js", "near.svg"]);
    site.release("a.js");
    settle(&document, |document| {
        let _ = document.layout(VIEW);
        is_quiet(document) && site.requests().len() == 3 && !document.is_loading().unwrap()
    });
    asked_for(&["a.js", "far.svg", "near.svg"]);
    settle(&document, |document| {
        let _ = document.layout(VIEW);
        document.evaluate("far.offsetWidth").unwrap() == "30"
    });
}

/// Scripts that nothing waits for go after the stylesheets, wherever they are in the head.
#[test]
fn stylesheets_go_before_scripts_that_can_wait() {
    let site = Site::new(
        &[("a.js", ""), ("b.js", ""), ("m.js", ""), ("a.css", "")],
        &["a.css"],
    );
    let mut early = engine(&site, true)
        .begin_response(Some(BASE), policy(), &DocumentResponse::default())
        .unwrap();
    early.source_came(
        "<head><script defer src=a.js></script><script type=module src=m.js></script>\
         <script src=b.js></script>",
    );
    let asked_for = |count: usize| {
        let started = Instant::now();
        while site.requests().len() < count && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        site.requests()
    };
    assert_eq!(asked_for(1), ["b.js"]);
    early.source_came("<link rel=stylesheet href=a.css>");
    assert_eq!(asked_for(2), ["a.css", "b.js"]);
    early.source_came("</head>");
    assert_eq!(asked_for(4), ["a.css", "a.js", "b.js", "m.js"]);
}

/// A stylesheet that a script links to is asked for at once, not when the page is next laid out.
#[test]
fn a_stylesheet_that_a_script_links_to_loads_before_the_next_layout() {
    let site = Site::new(
        &[("new.css", "p { display: none }"), ("print.css", "")],
        &["new.css"],
    );
    let source = "<p>text</p><b>more</b><script>setTimeout(() => {\
        for (const [href, media] of [['new.css', 'all'], ['print.css', 'print']]) {\
            const link = document.createElement('link');\
            link.rel = 'stylesheet'; link.media = media; link.href = href;\
            document.head.append(link);\
        }\
    }, 50)</script>";
    let document = load(&site, source, true, &[]);
    assert_eq!(text(&document), "text more");
    document.tick(Duration::from_millis(60)).unwrap();
    let started = Instant::now();
    while site.requests().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10), "it waits");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(site.requests(), ["new.css"]);
    site.release("new.css");
    settle(&document, |document| {
        let _ = document.layout(VIEW);
        is_quiet(document) && !document.is_loading().unwrap()
    });
    assert_eq!(text(&document), "more");
    assert_eq!(site.requests(), ["new.css"]);
}

/// However many scripts still come, a stylesheet that is found after them does not wait for one.
#[test]
fn a_late_stylesheet_does_not_wait_for_scripts() {
    let names: Vec<String> = (0..200).map(|at| format!("{at}.js")).collect();
    let mut files: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
    files.push(("late.css", ""));
    let held: Vec<_> = names.iter().map(String::as_str).collect();
    let site = Site::new(&files, &held);
    let mut early = engine(&site, true)
        .begin_response(Some(BASE), policy(), &DocumentResponse::default())
        .unwrap();
    for name in &names {
        early.source_came(&format!("<script src={name}></script>"));
    }
    early.source_came("<link rel=stylesheet href=late.css>");
    let started = Instant::now();
    while !site.requests().contains(&"late.css".to_string()) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it waits: {}",
            site.requests().len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(site.requests().len() < 100);
}

/// Images that scripts ask for come beside the page: it goes on, and hears when they are there.
#[test]
fn images_of_scripts_do_not_hold_the_page() {
    const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='30' height='20'/>";
    let site = Site::new(&[("a.svg", SVG), ("b.svg", SVG)], &["a.svg", "b.svg"]);
    let source = String::from(
        "<script>window.seen=[];log=(x)=>seen.push(x)</script><img id=here src=b.svg><p>text</p><script>\
         const image = new Image();\
         const say = (what) => log(what + ' ' + image.complete + ' ' + image.naturalWidth);\
         image.onload = () => say('load'); image.onerror = () => say('error');\
         image.src = 'a.svg'; image.decode().then(() => say('decoded')); say('asked');\
         const gone = new Image(); gone.onload = () => log('gone'); gone.src = 'a.svg';\
         gone.src = 'none.svg'; gone.onerror = () => log('none');\
         const here = document.getElementById('here'); log('here ' + here.complete);\
         here.onload = () => log('here ' + here.naturalHeight)</script>",
    );
    let log = |document: &Document| document.evaluate("seen.join()").unwrap();
    let document = load(&site, &source, true, &[]);
    assert!(text(&document).contains("text"));
    settle(&document, |document| log(document).contains("none"));
    assert_eq!(log(&document), "asked false 0,here false,none");
    site.release("a.svg");
    settle(&document, |document| log(document).contains("decoded"));
    site.release("b.svg");
    settle(&document, |document| log(document).contains("here 20"));
    assert_eq!(
        log(&document),
        "asked false 0,here false,none,load true 30,decoded true 30,here 20"
    );
    settle(&document, is_quiet);
    assert_eq!(site.blocking(), Vec::<String>::new());
}

/// What the document's own `<meta>` elements say holds for what loads ahead of them, too: nothing
/// is sent that they forbid.
#[test]
fn policies_in_the_document_hold_for_what_loads_ahead() {
    let source = "<meta name=referrer content=no-referrer>\
        <meta http-equiv=Content-Security-Policy content=\"style-src 'none'\">\
        <link rel=stylesheet href=x.css><script src=a.js></script><p>x</p>\
        <script>fetch('a.txt')</script>";
    for ahead in [false, true] {
        let site = Site::new(&[("a.js", ""), ("a.txt", ""), ("x.css", "p{}")], &[]);
        let document = load(&site, source, ahead, &[]);
        text(&document);
        settle(&document, is_quiet);
        assert_eq!(site.requests(), ["a.js", "a.txt"], "ahead: {ahead}");
        let referred = site.0.lock().unwrap().referred.clone();
        assert!(referred.is_empty(), "ahead: {ahead}, {referred:?}");
    }
}

/// A `<base>` that a policy refuses gives no addresses to what loads ahead, and frames without an
/// address of their own keep to what their page says about the referrer.
#[test]
fn a_refused_base_and_inherited_policies_hold_for_what_loads_ahead() {
    let source = "<meta name=referrer content=never>\
        <meta http-equiv=Content-Security-Policy content=\"base-uri 'none'\">\
        <base href=/other/><script src=a.js></script><p>x</p>\
        <iframe srcdoc=\"<script src=b.js></script>\"></iframe>";
    for ahead in [false, true] {
        let site = Site::new(&[("a.js", ""), ("b.js", "")], &[]);
        let document = load(&site, source, ahead, &[]);
        text(&document);
        settle(&document, is_quiet);
        let requests = site.requests();
        // (`QuickJS` has no frames: there only the scan can find `b.js`.)
        let requests = requests.join(" ");
        assert!(
            requests == "a.js b.js" || (requests == "a.js" && !cfg!(feature = "bmux_js")),
            "ahead: {ahead}, {requests}"
        );
        let referred = site.0.lock().unwrap().referred.clone();
        assert!(referred.is_empty(), "ahead: {ahead}, {referred:?}");
    }
}

/// Scripts that go after the head do so under the policies of the place where they are.
#[test]
fn scripts_that_can_wait_keep_the_policies_of_their_place() {
    let source = "<head><script defer src=a.js></script><meta name=referrer content=never>\
        <script defer src=b.js></script>\
        <meta http-equiv=Content-Security-Policy content=\"script-src 'none'\">\
        <script defer src=c.js></script></head><p>x</p>";
    let site = Site::new(&[("a.js", ""), ("b.js", ""), ("c.js", "")], &[]);
    let document = load(&site, source, true, &[]);
    text(&document);
    settle(&document, is_quiet);
    assert_eq!(site.requests(), ["a.js", "b.js"]);
    assert_eq!(site.0.lock().unwrap().referred, ["a.js"]);
}

/// `<meta name=referrer>` counts from where it stands, for scripts' own requests, too. The last
/// one with a known value wins.
#[test]
fn a_referrer_policy_in_the_document_counts_from_its_place() {
    let source = "<script src=a.js></script>\
        <meta name=Referrer content=no-referrer><meta name=referrer content=nonsense>\
        <script src=b.js></script>\
        <meta name=referrer content=never><meta name=referrer content=Origin>\
        <script src=c.js></script><script>fetch('c.txt')</script>";
    let files = ["a.js", "b.js", "c.js", "c.txt"].map(|path| (path, ""));
    for ahead in [false, true] {
        let site = Site::new(&files, &[]);
        let document = load(&site, source, ahead, &[]);
        text(&document);
        settle(&document, is_quiet);
        assert_eq!(site.requests().len(), 4, "ahead: {ahead}");
        let mut referred = site.0.lock().unwrap().referred.clone();
        referred.sort();
        let expected = ["a.js", "c.js", "c.txt"];
        assert_eq!(referred, expected, "ahead: {ahead}");
    }
}

/// Frames (which only our own engine has) run their scripts in one go.
#[cfg(feature = "bmux_js")]
mod frames {
    use super::*;

    fn frame(source: &str) -> String {
        let source = format!(
            "<script>log=parent.log;addEventListener('load',()=>log('loaded'))</script>{source}"
        );
        format!(
            "<iframe onload=\"log('frame')\" srcdoc=\"{}\"></iframe>",
            source.replace('"', "&quot;")
        )
    }

    fn both(files: &[(&str, &str)], source: &str) -> [String; 2] {
        [false, true].map(|ahead| {
            let site = Site::new(files, &[]);
            let document = load(&site, &format!("{LOG}{source}"), ahead, &[]);
            text(&document);
            settle(&document, is_quiet);
            log(&document)
        })
    }

    #[test]
    fn scripts_of_a_frame_keep_their_order() {
        let files = [
            (
                "one.js",
                "log('one' + document.querySelectorAll('p').length)",
            ),
            ("defer.js", "log('defer')"),
            ("async.js", "log('async')"),
            ("mod.js", "import {b} from './b.js'; log('mod' + b)"),
            ("b.js", "log('b'); export const b = 1;"),
        ];
        let source = frame(
            "<script defer src=defer.js></script><script async src=async.js></script>\
             <script src=one.js></script><p>x</p><script type=module src=mod.js></script>\
             <script>document.write('<b>y</b>'); log('inline' + document.querySelectorAll('p').length)</script>",
        );
        let [plain, ahead] = both(&files, &source);
        assert!(
            plain.contains("one0 inline1 async defer b mod1 loaded frame"),
            "{plain}"
        );
        assert_eq!(plain, ahead);
    }

    #[test]
    fn scripts_of_a_frame_see_its_styles() {
        let source = frame(
            "<link rel=stylesheet href=a.css><p>x</p>\
             <script>log(getComputedStyle(document.querySelector('p')).display)</script>",
        );
        let [plain, ahead] = both(&[("a.css", "p{display:none}")], &source);
        assert!(plain.contains("none loaded frame complete load"), "{plain}");
        assert_eq!(plain, ahead);
    }

    #[test]
    fn scripts_of_a_frame_wait_for_a_slow_stylesheet() {
        let site = Site::new(&[("a.css", "p{display:none}")], &["a.css"]);
        let source = frame(
            "<p>x</p><script>log('before')</script><link rel=stylesheet href=a.css>\
             <script>log(getComputedStyle(document.querySelector('p')).display)</script>\
             <script type=module>log(getComputedStyle(document.querySelector('p')).display)</script>",
        );
        let later = site.clone();
        let releases = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            later.release("a.css");
        });
        let document = load(&site, &format!("{LOG}{source}"), true, &[]);
        text(&document);
        settle(&document, is_quiet);
        releases.join().unwrap();
        assert!(
            log(&document).contains("before none none loaded frame complete load"),
            "{}",
            log(&document)
        );
    }

    #[test]
    fn load_of_a_frame_waits_for_what_its_scripts_inserted() {
        let source = frame(
            "<script>const s=document.createElement('script');s.src='late.js';\
             document.head.append(s)</script>",
        );
        let [plain, ahead] = both(&[("late.js", "log('late')")], &source);
        assert!(plain.contains("late loaded frame complete load"), "{plain}");
        assert_eq!(plain, ahead);
    }

    const TWO: &str = "<script>for(const u of ['a.js','b.js']){const s=document.createElement('script');\
        s.src=u;document.head.append(s)}log('two')</script>";

    #[test]
    fn a_removed_frame_runs_nothing_that_comes_later() {
        let site = Site::new(
            &[("a.js", "log('a')"), ("b.js", "log('b')")],
            &["a.js", "b.js"],
        );
        let document = load(&site, &format!("{LOG}{}", frame(TWO)), true, &[]);
        text(&document);
        settle(&document, |document| log(document).contains("two"));
        assert!(!log(&document).contains("load"), "{}", log(&document));
        document
            .evaluate("document.querySelector('iframe').remove()")
            .unwrap();
        let _ = document.take_console();
        site.release("a.js");
        site.release("b.js");
        settle(&document, is_quiet);
        std::thread::sleep(Duration::from_millis(30));
        settle(&document, is_quiet);
        let log = log(&document);
        assert!(!log.contains(" a") && !log.contains(" b"), "{log}");
        assert!(log.ends_with("complete load"), "{log}");
        assert_eq!(document.take_console().unwrap().len(), 0);
    }

    #[test]
    fn a_frame_that_removes_itself_runs_nothing_more() {
        let site = Site::new(
            &[
                ("a.js", "log('a');frameElement.remove()"),
                ("b.js", "log('b');frameElement.remove()"),
            ],
            &["a.js", "b.js"],
        );
        let document = load(&site, &format!("{LOG}{}", frame(TWO)), true, &[]);
        text(&document);
        settle(&document, |document| log(document).contains("two"));
        assert!(!log(&document).contains("load"), "{}", log(&document));
        site.release("a.js");
        site.release("b.js");
        std::thread::sleep(Duration::from_millis(50));
        settle(&document, is_quiet);
        let log = log(&document);
        assert_eq!(log.contains(" a"), !log.contains(" b"), "{log}");
    }
}

/// A script that was taken out of the document while the parser waited for it still runs, as in
/// other browsers.
#[test]
fn a_script_taken_out_while_the_parser_waits_still_runs() {
    let site = Site::new(&[("a.js", "log('a')")], &["a.js"]);
    let document = load(
        &site,
        &format!("{LOG}<script id=s src=a.js></script><script>log('after')</script>"),
        true,
        &[],
    );
    text(&document);
    document
        .evaluate("document.querySelector('#s').remove()")
        .unwrap();
    site.release("a.js");
    settle(&document, is_quiet);
    assert!(
        log(&document).starts_with("a after interactive"),
        "{}",
        log(&document)
    );
}

/// The console tells the lines of the whole document, wherever its source was cut, however long
/// its scripts wait, and also if it was open before its source was there.
#[test]
fn lines_count_over_a_source_that_comes_in_pieces() {
    let filler = "some text\n".repeat(1_000);
    let source = format!(
        "<p>\n<script src=a.js></script>\n<script>\nthrow new Error('x')</script>\n\
         {filler}<script>\n\nthrow new Error('y')</script>"
    );
    for (size, is_open) in [(7, false), (7, true), (600, true)] {
        let site = Site::new(&[("a.js", "\nthrow new Error('a')")], &["a.js"]);
        let mut early = engine(&site, true)
            .begin_response(Some(BASE), policy(), &DocumentResponse::default())
            .unwrap();
        let mut document = None;
        for piece in source.as_bytes().chunks(size) {
            early.source_came(std::str::from_utf8(piece).unwrap());
            if is_open && document.is_none() && early.has_content() {
                document = early.open().map(|page| page.load().unwrap());
            }
            if let Some(document) = &document {
                let _ = document.tick(Duration::ZERO);
            }
        }
        let document = match document {
            Some(document) => {
                drop(early);
                document
            }
            None => early.load(&source).unwrap(),
        };
        text(&document);
        site.release("a.js");
        settle(&document, is_quiet);
        let places: Vec<(String, u32)> = document
            .take_console()
            .unwrap()
            .into_iter()
            .filter_map(|message| message.source.map(|place| (place.url, place.line)))
            .collect();
        let page = BASE.to_string();
        assert_eq!(
            places,
            [(format!("{BASE}a.js"), 2), (page.clone(), 4), (page, 1_007)],
            "{size} {is_open}"
        );
    }
}

/// Beacons and reports of policies: nobody waits for them, and they need no page.
#[test]
fn what_nobody_waits_for_goes_on_without_the_page() {
    let site = Site::new(
        &[("beacon", ""), ("csp", ""), ("late", "")],
        &["beacon", "csp", "late"],
    );
    let policy = "script-src 'self' 'unsafe-inline'; img-src 'none'; report-uri /csp";
    let document = load(
        &site,
        "<p id=out></p><img src=no.png><script>
            const sent = navigator.sendBeacon('/beacon', 'ping');
            document.getElementById('out').textContent = 'sent ' + sent;
        </script>",
        true,
        &[("Content-Security-Policy", policy)],
    );
    settle(&document, |document| text(document) == "sent true");
    settle(&document, |_| site.requests() == ["beacon", "csp"]);
    settle(&document, is_quiet);
    assert!(!document.is_loading().unwrap());
    assert_eq!(site.blocking(), Vec::<String>::new());
    document
        .evaluate("addEventListener('pagehide', () => navigator.sendBeacon('/late')); 0")
        .unwrap();
    document
        .evaluate("dispatchEvent(new Event('pagehide')); 0")
        .unwrap();
    drop(document);
    let until = Instant::now() + Duration::from_secs(10);
    while site.requests() != ["beacon", "csp", "late"] {
        assert!(Instant::now() < until, "it is sent: {:?}", site.requests());
        std::thread::sleep(Duration::from_millis(5));
    }
    for path in ["beacon", "csp", "late"] {
        site.release(path);
    }
    while site.0.lock().unwrap().open > 0 {
        assert!(Instant::now() < until, "they end");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What a document is started for is what its first scripts see, and stylesheets that come one
/// after the other, in another order than theirs, give the page the styles that they give
/// together.
#[test]
fn a_started_document_knows_its_viewport_and_takes_its_sheets_as_they_come() {
    let viewport = Viewport::new(100, 40);
    let sheets = [
        (
            "a.css",
            "@layer one, two; p { color: rgb(1, 1, 1); width: 50px }",
        ),
        (
            "b.css",
            "@layer two { i { width: 20px } } @property --p { syntax: '*'; inherits: false;
             initial-value: 7px } b { padding-left: var(--p) }",
        ),
        (
            "c.css",
            "@layer one { i { width: 10px } } * { margin-top: 3px } p { width: 60px }",
        ),
        ("d.css", "p { height: 9px } b { --p: 8px }"),
        (
            "e.js",
            "log(innerWidth, ...['p', 'i', 'b'].map((name) => {
                const style = getComputedStyle(document.querySelector(name));
                return [style.width, style.height, style.color, style.marginTop,
                    style.paddingLeft, style.getPropertyValue('--p')].join();
            }))",
        ),
    ];
    let names = ["a.css", "b.css", "c.css", "d.css"];
    let links: String = names
        .iter()
        .map(|name| format!("<link rel=stylesheet href={name}>"))
        .collect();
    let html = format!(
        "<!doctype html>{links}<p>one</p><i style='display: block'>two</i><b>three</b>{LOG}\
         <script src=e.js defer></script>"
    );
    let logged = |order: &[&'static str]| {
        let site = Site::new(&sheets, &names);
        let document = load(&site, &html, true, &[]);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for name in order {
                    std::thread::sleep(Duration::from_millis(20));
                    site.release(name);
                }
            });
            assert!(document.start(viewport, None).unwrap());
        });
        settle(&document, is_quiet);
        log(&document)
    };
    let expected = logged(&names);
    let width = u32::from(viewport.cols) * u32::from(viewport.cell_px.width);
    assert!(expected.contains(&width.to_string()), "{expected}");
    for order in [
        ["d.css", "c.css", "b.css", "a.css"],
        ["b.css", "d.css", "a.css", "c.css"],
        ["c.css", "a.css", "d.css", "b.css"],
    ] {
        assert_eq!(logged(&order), expected, "{order:?}");
    }
}

/// A document whose time goes on by itself.
fn live(site: &Site, source: &str) -> Document {
    engine_with(site, true, |hooks| {
        hooks.live_time = true;
        hooks.spawn_lasting = hooks.spawn.clone();
    })
    .load_response(source, Some(BASE), policy(), &DocumentResponse::default())
    .unwrap()
}

#[test]
fn live_time_goes_on_while_a_script_runs() {
    let script = "const date = Date.now(), from = performance.now(); let turns = 0;
        while (performance.now() - from < 20 && ++turns < 1e7);
        [performance.now() - from >= 20, Date.now() - date >= 19, Number.isInteger(Date.now())].join(' ')";
    let document = live(&Site::new(&[], &[]), "<p>content</p>");
    assert_eq!(document.evaluate(script).unwrap(), "true true true");
    assert!(document.time().unwrap() >= Duration::from_millis(20));
    // Who does not want to wait goes to what is due.
    document
        .evaluate("window.out = []; setTimeout(() => out.push(performance.now() >= 60000), 60000)")
        .unwrap();
    let wake = document.next_wake().unwrap().unwrap();
    assert!(wake > document.time().unwrap());
    document.tick(wake).unwrap();
    assert_eq!(log(&document), "true");
    assert!(document.time().unwrap() >= wake);
    // Elsewhere only the host says what time it is.
    let told = load(&Site::new(&[], &[]), "<p>content</p>", true, &[]);
    told.tick(Duration::from_millis(7)).unwrap();
    let script = "for (let i = 0; i < 1e5; i++); performance.now()";
    assert_eq!(told.evaluate(script).unwrap(), "7");
    assert_eq!(told.time().unwrap(), Duration::from_millis(7));
}

#[test]
fn tasks_that_ask_for_more_leave_room_for_the_host() {
    let document = live(&Site::new(&[], &[]), "<p>content</p>");
    document
        .evaluate(
            "window.turns = 0; const channel = new MessageChannel();
            channel.port1.onmessage = () => { turns++; channel.port2.postMessage(0); };
            channel.port2.postMessage(0);",
        )
        .unwrap();
    for _ in 0..3 {
        let started = Instant::now();
        document.tick(Duration::ZERO).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    assert!(document.next_wake().unwrap().unwrap() <= document.time().unwrap());
    let turns: u32 = document.evaluate("turns").unwrap().parse().unwrap();
    assert!(turns > 3, "{turns}");
}

#[test]
fn a_fetch_is_sent_while_its_script_goes_on() {
    let site = Site::new(&[("x.txt", "text")], &[]);
    let document = live(&site, "<p>content</p>");
    let is_sent = || site.requests().contains(&"x.txt".to_string());
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| {
            let started = Instant::now();
            while !is_sent() && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Instant::now()
        });
        document
            .evaluate(
                "window.out = []; fetch('x.txt').then((r) => r.text()).then((t) => out.push(t));
                const from = performance.now(); while (performance.now() - from < 500);",
            )
            .unwrap();
        let ended = Instant::now();
        assert!(sent.join().unwrap() < ended);
    });
    assert!(is_sent());
    settle(&document, |document| log(document) == "text");
}
