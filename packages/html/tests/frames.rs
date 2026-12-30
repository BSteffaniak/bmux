//! `<iframe>` browsing contexts: each frame document is another realm of the page's
//! `bmux_js` heap. `QuickJS` has one realm per runtime here, so frames are `bmux_js` only
//! (`contentWindow` stays `null` on the `QuickJS` engine).

#![cfg(all(feature = "bmux_js", any(feature = "simulator", feature = "native")))]

use std::sync::Arc;
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{NetworkPolicy, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{AssetRequest, HtmlEngine, NetworkHooks};

/// Serves `https://frames.test/<name>.html` documents with framing and policy headers.
struct FrameServer;

impl BlockingTransport for FrameServer {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let url = request.url.as_str().to_string();
        let name = url
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim_end_matches(".html")
            .to_string();
        let mut headers = HeaderList::new();
        headers.append("Content-Type", "text/html");
        match name.as_str() {
            "deny" => headers.append("X-Frame-Options", "DENY"),
            "sameorigin" => headers.append("X-Frame-Options", "SAMEORIGIN"),
            "ancestors" => {
                headers.append("X-Frame-Options", "DENY");
                headers.append(
                    "Content-Security-Policy",
                    "frame-ancestors https://app.test",
                );
            }
            "none" => headers.append("Content-Security-Policy", "frame-ancestors 'none'"),
            "noeval" => headers.append("Content-Security-Policy", "script-src 'unsafe-inline'"),
            "plain" => headers.append("Access-Control-Allow-Origin", "*"),
            _ => {}
        }
        if name == "asks" {
            let body = "<script>const tell = (what) => parent.postMessage(what, '*');
                fetch('http://far.test/plain.html').then(() => tell('got it'), () => tell('refused'));</script>";
            return Ok(HttpResponse::new(200, headers, body));
        }
        let body = format!(
            "<script>let e; try {{ eval('1'); e = 'eval'; }} catch (x) {{ e = x.name; }} parent.postMessage('{name}:' + e, '*');</script>"
        );
        Ok(HttpResponse::new(200, headers, body))
    }
}

const BASE: &str = "https://app.test/site/";

fn assets(request: &AssetRequest) -> Option<Vec<u8>> {
    let body: &str = match request.url.as_str() {
        "https://app.test/site/a.mjs" => "export const who = 'a';",
        "https://app.test/site/b.mjs" => "export const who = 'b';",
        "https://app.test/site/child.html" => {
            "<!doctype html><title>child</title><script>window.childValue = 42; \
             window.childOrigin = location.origin; \
             addEventListener('message', (e) => { parent.postMessage('echo:' + e.data, '*'); });\
             </script><p id=p>from src</p>"
        }
        "https://app.test/site/loop.html" => {
            "<script>window.loads = 0</script><iframe src='loop.html#again' onload='loads++'></iframe>"
        }
        url if url.starts_with("https://app.test/site/again.html?") => {
            "<script>if (++top.count < 30) location.href = 'again.html?' + top.count</script>"
        }
        _ => return None,
    };
    Some(body.as_bytes().to_vec())
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

/// Run due timers until nothing is scheduled.
fn settle(document: &bmux_html::Document) {
    for ms in 1..200 {
        document.tick(Duration::from_millis(ms)).unwrap();
        if document.next_wake().unwrap().is_none() {
            break;
        }
    }
}

macro_rules! frames_suite {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn load(source: &str) -> bmux_html::Document {
                let engine: HtmlEngine = $engine;
                let document = engine
                    .with_resolver(Arc::new(assets))
                    .load(source, Some(BASE), PagePolicy::default())
                    .expect("load");
                let _ = document.layout(Viewport::new(40, 10));
                document
            }

            #[test]
            fn a_removed_iframe_loses_its_document_and_gets_a_new_one_when_put_back() {
                let document = load(
                    r#"<body><iframe id=f srcdoc="<script>parent.runs = (parent.runs || 0) + 1</script><p>in"></iframe></body>"#,
                );
                let shown = || document.frames().unwrap().len();
                // (The simulator shows no frames.)
                let native = stringify!($name) == "native";
                assert_eq!((eval(&document, "runs + ':' + frames.length"), shown()), ("1:1".to_string(), usize::from(native)));
                eval(&document, "window.f = document.getElementById('f'); window.w = f.contentWindow; f.remove()");
                assert_eq!((eval(&document, "runs + ':' + frames.length"), shown()), ("1:0".to_string(), 0));
                // What still refers to the old window can use it.
                assert_eq!(eval(&document, "typeof w.document"), "object");
                eval(&document, "document.body.append(f)");
                assert_eq!((eval(&document, "f.contentWindow !== w && runs + ':' + frames.length"), shown()), ("2:1".to_string(), usize::from(native)));
            }

            /// The order is Chromium's, except that it fires `load` of a frame without `src` and
            /// `srcdoc` at once when it is put in.
            #[test]
            fn events_of_frames_and_their_page_come_in_order() {
                let document = load(
                    r#"<body><script>
                    window.log = []; window.say = (what) => log.push(what);
                    document.onreadystatechange = () => say(document.readyState);
                    document.addEventListener('DOMContentLoaded', () => say('content'));
                    addEventListener('load', () => say('window'));
                    </script>
                    <iframe id=a onload="say('a')" srcdoc="<script>parent.say('a script'); document.addEventListener('DOMContentLoaded', () => parent.say('a content')); addEventListener('load', () => parent.say('a window'))</script><iframe srcdoc='<script>top.say(1)</script>' onload='top.say(2)'></iframe>"></iframe>
                    <iframe id=missing src="missing.html" onload="say('missing ' + this.contentDocument)"></iframe>
                    <script>say('last')</script></body>"#,
                );
                assert_eq!(
                    eval(&document, "log.join()"),
                    "last,interactive,content,a script,a content,1,2,a window,a,missing null,complete,window"
                );
            }

            #[test]
            fn frames_put_in_later_load_by_themselves() {
                let document = load("<body></body>");
                let script = "
                    window.log = []; window.say = (what) => log.push(what);
                    window.make = (name, inner) => {
                        const frame = document.createElement('iframe');
                        frame.onload = () => say(name);
                        if (inner !== undefined) frame.srcdoc = `<script>parent.say('${name} script'); ${inner}</script>`;
                        document.body.append(frame);
                        return frame;
                    };
                    make('blank'); make('one', '');
                    make('gone', '').remove();
                    window.away = make('away', 'parent.away.remove(); setTimeout(() => top.say(\\'late\\')); </script><script>top.say(\\'second\\')');
                    make('read', '').contentWindow.x = 1;
                    document.body.insertAdjacentHTML('beforeend', `<div><iframe srcdoc='<script>parent.say(\"markup\")</script>'></iframe></div>`);
                    say('end'); log.join()";
                assert_eq!(eval(&document, script), "read script,end");
                assert!(document.next_wake().unwrap().is_some());
                settle(&document);
                assert_eq!(
                    eval(&document, "log.join()"),
                    "read script,end,read,blank,one script,one,away script,markup"
                );
                assert!(document.next_wake().unwrap().is_none());
                // One that is moved loads again, and so does one with another document.
                eval(&document, "log.length = 0; const [, one] = document.querySelectorAll('iframe'); document.body.prepend(one)");
                settle(&document);
                assert_eq!(eval(&document, "log.join()"), "one script,one");
                eval(&document, "log.length = 0; document.querySelector('iframe').srcdoc = 'x'");
                settle(&document);
                assert_eq!(eval(&document, "log.join()"), "one");
            }

            #[test]
            fn frames_have_limits() {
                // Its own document in a frame, and one in itself, stay empty.
                let document = load(
                    r#"<body><script>window.loads = 0</script><iframe src="loop.html" onload="loads++"></iframe><iframe src=#x onload="loads++"></iframe></body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "const w = frames[0], inner = w.frames[0]; [loads, w.loads, inner.location.href, inner.document.querySelectorAll('body *').length].join()"
                    ),
                    "2,1,about:blank,0"
                );
                // Frames in frames without end.
                let document = load(
                    r#"<body><script>
                    window.depth = 0;
                    window.text = '<script>top.depth++; const f = document.createElement("iframe"); f.srcdoc = top.text; document.documentElement.append(f)<\/script>';
                    </script><script>const f = document.createElement('iframe'); f.srcdoc = text; document.body.append(f)</script></body>"#,
                );
                settle(&document);
                assert_eq!(eval(&document, "depth"), "10");
                // A frame that asks for another one does not hold back `load`.
                let document = load(
                    r#"<body><script>
                    window.count = 0; window.at = 0;
                    addEventListener('load', () => { at = count; });
                    window.more = () => { if (++count < 40) { const f = document.createElement('iframe'); f.onload = more; document.body.append(f); } };
                    more();
                    </script></body>"#,
                );
                assert_eq!(eval(&document, "at > 0 && at < 20"), "true");
                settle(&document);
                assert_eq!(eval(&document, "count"), "40");
                // A document that goes elsewhere again and again.
                let document = load(
                    r#"<body><script>window.count = 0</script><iframe srcdoc="<script>top.count++; location.href = 'again.html?' + top.count</script>"></iframe></body>"#,
                );
                settle(&document);
                assert_eq!(eval(&document, "count > 1 && document.readyState"), "complete");
            }

            #[test]
            fn the_name_of_a_frame_is_its_window_and_its_id_the_element() {
                let document = load(
                    r#"<body><p id=inner></p><iframe id=byid name=byname srcdoc="<p id=inner>in"></iframe></body>"#,
                );
                assert_eq!(
                    eval(&document, "[byid.localName, byname === byid.contentWindow, byname.inner.textContent, inner === document.querySelector('p')].join()"),
                    "iframe,true,in,true"
                );
            }

            #[test]
            fn handlers_of_a_frame_take_their_place_among_its_listeners() {
                let document = load(
                    r#"<body><script>window.log = [];</script><iframe id=f srcdoc="<head><script>
                        const say = (what) => () => parent.log.push(what);
                    </script></head><body onload='say(&quot;body&quot;)()'><b id=b onclick='say(&quot;attribute&quot;)()'></b><script>
                        addEventListener('load', say('late'));
                        document.getElementById('b').addEventListener('click', say('1'));
                    </script></body>"></iframe></body>"#,
                );
                assert_eq!(eval(&document, "log.splice(0).join()"), "body,late");
                eval(&document, "document.getElementById('f').contentDocument.getElementById('b').click()");
                assert_eq!(eval(&document, "log.join()"), "attribute,1");
            }

            #[test]
            fn srcdoc_frames_are_separate_realms_linked_to_their_parent() {
                let document = load(
                    r#"<body><script>window.log = [];</script>
                    <iframe id=f srcdoc="<script>window.inner = 7; parent.log.push('child ran:' + (frameElement && frameElement.id));</script><p id=q>hello</p>"
                        onload="log.push('iframe load')"></iframe>
                    <script>addEventListener('load', () => log.push('window load'));</script></body>"#,
                );
                assert_eq!(
                    eval(&document, "log.join()"),
                    "child ran:f,iframe load,window load"
                );
                assert_eq!(
                    eval(
                        &document,
                        "const f = document.getElementById('f'); const w = f.contentWindow;
                         [w.inner, typeof inner, w.document.getElementById('q').textContent,
                          f.contentDocument === w.document, w.parent === window, w.top === window,
                          w.frameElement === f, frames[0] === w, length, w.Array !== Array,
                          w.eval('[1]') instanceof w.Array, Array.isArray(w.eval('[1]')),
                          window.parent === window, frameElement].join()"
                    ),
                    "7,undefined,hello,true,true,true,true,true,1,true,true,true,true,"
                );
            }

            /// Each frame makes a realm while `map` holds the array it fills.
            #[test]
            fn frames_made_in_a_callback_leave_the_list_alone() {
                let document = load(
                    r#"<body><script>
                    const made = [1, 2, 3, 4, 5, 6].map((n) => {
                        const frame = document.createElement('iframe');
                        frame.srcdoc = '<p>x';
                        document.body.append(frame);
                        frame.contentWindow.n = n;
                        // Enough for collections.
                        for (let i = 0; i < 60000; i++) ({ i, text: 'a' + i });
                        return { n, own: [n] };
                    });
                    window.sums = made.map(({ n, own }) => n + own[0]).join();
                    </script></body>"#,
                );
                assert_eq!(eval(&document, "sums"), "2,4,6,8,10,12");
            }

            #[test]
            fn post_message_crosses_frames_with_source_and_origin() {
                let document = load(
                    r#"<body><script>window.got = [];
                    addEventListener('message', (e) => got.push(e.data + '|' + e.origin + '|' + (e.source === document.getElementById('c').contentWindow)));
                    </script><iframe id=c src="child.html"></iframe></body>"#,
                );
                assert_eq!(
                    eval(&document, "{ const w = document.getElementById('c').contentWindow; [w.childValue, w.childOrigin, w.document.getElementById('p').textContent].join() }"),
                    "42,https://app.test,from src"
                );
                eval(
                    &document,
                    "{ const w = document.getElementById('c').contentWindow;
                     w.postMessage({ n: 1 }.n, '*');
                     w.postMessage('wrong', 'https://elsewhere.test');
                     w.postMessage('same', '/'); }",
                );
                settle(&document);
                assert_eq!(
                    eval(&document, "got.join(' ')"),
                    "echo:1|https://app.test|true echo:same|https://app.test|true"
                );
            }

            #[test]
            fn cross_origin_frames_get_a_restricted_window() {
                let document = load(
                    r#"<body><script>window.got = [];
                    addEventListener('message', (e) => got.push(e.data + '|' + e.origin));</script>
                    <iframe id=s sandbox="allow-scripts" srcdoc="<script>window.secret = 1; addEventListener('message', (e) => e.source.postMessage('pong:' + e.data + ':' + e.origin, '*'));</script>"></iframe>
                    </body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "const s = document.getElementById('s'); const w = s.contentWindow;
                         let blocked; try { w.secret; } catch (e) { blocked = e.name; }
                         [s.contentDocument, blocked, w.closed, w.window === w, w.parent === window,
                          'postMessage' in w].join()"
                    ),
                    ",SecurityError,false,true,true,true"
                );
                eval(&document, "document.getElementById('s').contentWindow.postMessage('ping', '*')");
                settle(&document);
                assert_eq!(eval(&document, "got.join()"), "pong:ping:https://app.test|null");
            }

            #[test]
            fn sandboxed_frames_without_allow_scripts_run_no_scripts() {
                let document = load(
                    r#"<body><iframe id=s sandbox="allow-same-origin" srcdoc="<script>parent.ran = true;</script><b>x</b>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(&document, "[typeof ran, document.getElementById('s').contentDocument.querySelector('b').textContent].join()"),
                    "undefined,x"
                );
            }

            #[test]
            fn scripts_of_frames_run_as_their_document_is_parsed() {
                let document = load(
                    r#"<body><iframe id=f srcdoc="<body><p>1</p><script>
                    top.seen = [document.querySelectorAll('p').length, document.readyState];
                    document.write('<p>2</p><scr' + 'ipt>top.seen.push(document.querySelectorAll(`p`).length); document.write(`<p>3</p>`)</scr' + 'ipt><p>4</p>');
                    </script><p>5</p><script>top.seen.push(document.querySelectorAll('p').length); </script></body>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "seen.join() + ' ' + [...f.contentDocument.querySelectorAll('p')].map((p) => p.textContent).join('')"
                    ),
                    "1,loading,2,5 12345"
                );
            }

            /// The rest of the document is neither parsed nor run then.
            #[test]
            fn scripts_may_take_out_the_frame_that_is_parsed() {
                for remove in [
                    "top.document.querySelector('#outer').remove()",
                    "parent.document.querySelector('#inner').remove()",
                    "top.document.body.textContent = ''",
                ] {
                    let document = load("<body></body>");
                    let script = format!(
                        "window.log = [];
                        const inner = `<script>const page = top; page.log.push('in'); {remove}; page.log.push('still ' + top); document.write('<p>x</p>')<\\/script><script>page.log.push('no')<\\/script>`;
                        window.innerText_ = inner;
                        const f = document.createElement('iframe');
                        f.id = 'outer';
                        f.srcdoc = `<body><script>const i = document.createElement('iframe'); i.id = 'inner'; i.srcdoc = top.innerText_; i.onload = () => top.log.push('load'); document.body.append(i)<\\/script></body>`;
                        document.body.append(f);"
                    );
                    eval(&document, &script);
                    settle(&document);
                    assert_eq!(eval(&document, "log.join()"), "in,still null", "{remove}");
                }
            }

            #[test]
            fn a_document_is_whole_though_its_scripts_do_not_run() {
                let document = load(
                    r#"<body><iframe id=f sandbox="allow-same-origin" srcdoc="<script>1</script><p>1</p><script>2</script><p>2</p>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(&document, "f.contentDocument.querySelectorAll('p').length"),
                    "2"
                );
            }

            /// (What a script sees is what Chromium shows it.)
            #[test]
            fn the_window_of_a_removed_frame_reaches_nothing() {
                let document = load(
                    r#"<body><iframe id=same srcdoc="<p>x</p><iframe srcdoc='<script>window.look = () => [parent, top, frameElement, closed].join()</script>'></iframe><script>window.look = () => [parent, top, frameElement, closed, length].join(); addEventListener('message', () => top.log.push('message')); setTimeout(() => parent.log.push('timer'), 50)</script>"></iframe>
                    <iframe id=other sandbox="allow-scripts" srcdoc="<p>y</p><script>const page = parent; onmessage = () => page.postMessage('answer', '*')</script>"></iframe></body>"#,
                );
                eval(
                    &document,
                    "window.log = []; onmessage = (e) => log.push(e.data);
                    window.a = same.contentWindow; window.b = other.contentWindow; window.c = a.frames[0];
                    window.kept = same;
                    window.look = (w) => [w.parent, w.top, w.closed, w.length, w.opener].map(String).join();",
                );
                assert_eq!(eval(&document, "[a.closed, b.closed, a.parent === window, b.top === window].join()"), "false,false,true,true");
                let gone = "null,null,true,0,null";
                // At once, not only after the script.
                assert_eq!(
                    eval(&document, "same.remove(); other.remove(); [look(a), look(b)].join(';')"),
                    format!("{gone};{gone}")
                );
                assert_eq!(eval(&document, "[a.look(), c.look()].join(';')"), ",,,true,0;,,,true");
                assert_eq!(
                    eval(
                        &document,
                        "[a.frameElement, a.frames[0], a.localStorage, a.sessionStorage, a.document.defaultView, a.open('x'), b.window, b.self, b.frames, kept.contentWindow, kept.contentDocument, a.document.querySelector('iframe').contentWindow].map(String).join()"
                    ),
                    "null,undefined,null,null,null,null,null,null,null,null,null,null"
                );
                assert_eq!(
                    eval(&document, "[a.innerWidth, a.window === a, a.document.querySelector('p').textContent].join()"),
                    "0,true,x"
                );
                // It neither hears, nor goes anywhere, nor takes the page elsewhere.
                eval(
                    &document,
                    "for (const w of [a, b]) { w.postMessage('to it', '*'); w.location.href = 'again.html?100'; }
                    a.setTimeout(() => log.push('late timer'), 0);",
                );
                settle(&document);
                assert_eq!(eval(&document, "log.join() + ' ' + frames.length + ' ' + kept.src + kept.getAttribute('srcdoc').slice(0, 3)"), " 0 <p>");
                assert!(document.take_activations().unwrap().is_empty());
                assert_eq!(eval(&document, "[look(a), look(b)].join(';')"), format!("{gone};{gone}"));
            }

            #[test]
            fn frames_put_in_later_are_sandboxed() {
                let document = load("<body></body>");
                eval(
                    &document,
                    "window.got = []; addEventListener('message', (e) => got.push(e.data + ' ' + e.origin));
                    for (const [name, sandbox] of [['none', ''], ['scripts', 'allow-scripts']]) {
                        const f = document.createElement('iframe');
                        f.setAttribute('sandbox', sandbox);
                        f.srcdoc = `<script>parent.postMessage('${name} ran', '*')</script>`;
                        f.onload = () => got.push(name + ' ' + f.contentDocument);
                        document.body.append(f);
                    }",
                );
                settle(&document);
                assert_eq!(
                    eval(&document, "got.sort().join()"),
                    "none null,scripts null,scripts ran null"
                );
            }

            #[test]
            fn changing_srcdoc_loads_a_new_document() {
                let document = load(
                    r#"<body><iframe id=f srcdoc="<i>one</i>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "const f = document.getElementById('f'); const first = f.contentWindow;
                         f.srcdoc = '<script>window.v = 2</script><i>two</i>';
                         [f.contentWindow === first, f.contentWindow.v, f.contentDocument.querySelector('i').textContent].join()"
                    ),
                    "false,2,two"
                );
            }

            #[test]
            fn frames_navigate_through_their_location() {
                let document = load(
                    r#"<body><iframe id=a srcdoc="<i>a</i>"></iframe><iframe id=b sandbox="allow-scripts" srcdoc="<i>b</i>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "{ const a = document.getElementById('a'), b = document.getElementById('b');
                           a.contentWindow.location.href = 'child.html';
                           b.contentWindow.location = 'child.html';
                           [a.contentWindow.childValue, a.getAttribute('src'), b.contentDocument === null /* still sandboxed */,
                            b.getAttribute('src')].join() }"
                    ),
                    "42,https://app.test/site/child.html,true,https://app.test/site/child.html"
                );
            }

            #[test]
            fn each_frame_resolves_modules_through_its_own_import_map() {
                let document = load(
                    r#"<body><script type="importmap">{"imports": {"lib": "./a.mjs"}}</script>
                    <script type="module">import { who } from 'lib'; window.who = who;</script>
                    <iframe id=f srcdoc='<script type="importmap">{"imports": {"lib": "./b.mjs"}}</script><script type="module">import { who } from "lib"; window.who = who;</script>'></iframe></body>"#,
                );
                settle(&document);
                assert_eq!(
                    eval(&document, "[who, document.getElementById('f').contentWindow.who].join()"),
                    "a,b"
                );
            }

            #[test]
            fn srcdoc_and_blank_frames_report_their_url_and_resolve_against_the_parent() {
                let document = load(
                    r#"<body><iframe id=s srcdoc="<a id=a href='child.html'>x</a>"></iframe><iframe id=b></iframe></body>"#,
                );
                assert_eq!(
                    eval(
                        &document,
                        "{ const s = document.getElementById('s').contentWindow, b = document.getElementById('b').contentWindow;
                           [s.location.href, s.document.URL, s.document.getElementById('a').href, s.document.baseURI,
                            b.location.href, s.location.origin, new s.URL('x', s.document.baseURI).href].join(' ') }"
                    ),
                    "about:srcdoc about:srcdoc https://app.test/site/child.html https://app.test/site/ about:blank https://app.test https://app.test/site/x"
                );
            }

            #[test]
            fn window_open_navigates_a_frame_by_name() {
                let document = load(r#"<body><iframe name=side srcdoc="<i>x</i>"></iframe></body>"#);
                assert_eq!(
                    eval(&document, "{ const w = window.open('child.html', 'side'); [w === frames[0], w.childValue].join() }"),
                    "true,42"
                );
            }

            #[test]
            fn each_frame_has_its_own_content_security_policy() {
                let document = load(
                    r#"<body><iframe id=f srcdoc="<html><head><meta http-equiv=Content-Security-Policy content=&quot;script-src 'unsafe-inline'&quot;></head><body><script>try { eval('1'); window.evalRan = true; } catch (e) { window.evalRan = e.name; }</script></body></html>"></iframe></body>"#,
                );
                assert_eq!(
                    eval(&document, "[eval('1 + 1'), document.getElementById('f').contentWindow.evalRan].join()"),
                    "2,EvalError"
                );
            }
        }
    };
}

#[test]
fn fetched_frames_follow_their_response_headers() {
    let engines = [
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
        #[cfg(feature = "native")]
        HtmlEngine::native(),
    ];
    for engine in engines {
        let document = engine
            .with_network(NetworkHooks {
                transport: Some(Arc::new(FrameServer)),
                ..NetworkHooks::default()
            })
            .load(
                r#"<body><script>window.got = []; addEventListener('message', (e) => got.push(e.data));</script>
                <iframe src="https://frames.test/plain.html"></iframe>
                <iframe src="https://frames.test/deny.html" onload="got.push('deny:' + this.contentDocument)"></iframe>
                <iframe src="https://frames.test/sameorigin.html"></iframe>
                <iframe src="https://frames.test/ancestors.html"></iframe>
                <iframe src="https://frames.test/none.html"></iframe>
                <iframe src="https://frames.test/noeval.html"></iframe></body>"#,
                Some(BASE),
                PagePolicy {
                    script: ScriptPolicy::On,
                    network: NetworkPolicy::Allow {
                        hosts: std::collections::BTreeSet::new(),
                    },
                    ..PagePolicy::default()
                },
            )
            .expect("load");
        let _ = document.layout(Viewport::new(40, 10));
        settle(&document);
        let refused: Vec<String> = document
            .take_console()
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .filter(|t| t.starts_with("refused to display"))
            .collect();
        assert_eq!(refused.len(), 3, "{refused:?}");
        assert_eq!(
            eval(&document, "got.sort().join(' ')"),
            "ancestors:eval deny:null noeval:EvalError plain:eval"
        );
    }
}

#[cfg(feature = "simulator")]
frames_suite!(simulator, HtmlEngine::simulator());
#[cfg(feature = "native")]
frames_suite!(native, HtmlEngine::native());

/// Input over a frame shown in its `<iframe>` goes to the frame's document (the native
/// backend composes frames into the page's layout).
#[cfg(feature = "native")]
mod frame_input {
    use super::*;
    use bmux_html::models::{CellPoint, InputEvent};

    fn load(source: &str) -> bmux_html::Document {
        let document = HtmlEngine::native()
            .with_resolver(Arc::new(assets))
            .load(source, Some(BASE), PagePolicy::default())
            .expect("load");
        let _ = document.layout(Viewport::new(60, 20));
        document
    }

    /// The cell of the first text run reading `text` in the page's latest layout.
    fn cell_of_text(document: &bmux_html::Document, text: &str) -> CellPoint {
        let snapshot = document.layout(Viewport::new(60, 20));
        let run = snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap_or_else(|| {
                panic!(
                    "no run reading {text:?}: {:?}",
                    snapshot.runs.iter().map(|r| &r.text).collect::<Vec<_>>()
                )
            });
        CellPoint::new(run.origin.col, run.origin.row)
    }

    #[test]
    fn clicks_keys_and_links_reach_the_frame_document() {
        let document = load(
            r#"<body><p>top</p><iframe id=f width=400 height=160 srcdoc="<button id=b onclick='parent.clicked = (parent.clicked || 0) + 1'>press</button> <input id=i onfocus='parent.focused = true'> <a href=child.html>go</a>"></iframe></body>"#,
        );
        let press = cell_of_text(&document, "press");
        document
            .dispatch(InputEvent::Click { point: press })
            .unwrap();
        assert_eq!(eval(&document, "String(window.clicked)"), "1");
        // A click on the input focuses it in the frame; typing goes there.
        let snapshot = document.layout(Viewport::new(60, 20));
        let input = snapshot
            .focusables
            .iter()
            .find(|f| {
                f.node.frame() != bmux_html::models::FrameId::TOP
                    && f.role == bmux_html::models::FocusRole::Input
            })
            .expect("the frame's input is a focus target");
        document
            .dispatch(InputEvent::Click {
                point: CellPoint::new(input.rect.col, input.rect.row),
            })
            .unwrap();
        document
            .dispatch(InputEvent::Text { text: "hey".into() })
            .unwrap();
        assert_eq!(
            eval(
                &document,
                "[window.focused, document.getElementById('f').contentDocument.getElementById('i').value].join()"
            ),
            "true,hey"
        );
        // A link in the frame navigates the frame.
        let go = cell_of_text(&document, "go");
        let outcome = document.dispatch(InputEvent::Click { point: go }).unwrap();
        assert!(outcome.activations.is_empty(), "{outcome:?}");
        assert_eq!(
            eval(
                &document,
                "String(document.getElementById('f').contentWindow.childValue)"
            ),
            "42"
        );
    }

    #[test]
    fn focus_steps_into_frames_and_wheels_scroll_them() {
        let document = load(
            r#"<body><input id=top><iframe id=f width=400 height=64 srcdoc="<input id=i onfocus='parent.focused = true'><div style='height: 2000px'>tall</div>"></iframe></body>"#,
        );
        document
            .dispatch(InputEvent::FocusStep { backwards: false })
            .unwrap();
        document
            .dispatch(InputEvent::FocusStep { backwards: false })
            .unwrap();
        document
            .dispatch(InputEvent::Text { text: "in".into() })
            .unwrap();
        assert_eq!(
            eval(
                &document,
                "[window.focused, document.getElementById('f').contentDocument.getElementById('i').value].join()"
            ),
            "true,in"
        );
        let frame_offset = |document: &bmux_html::Document| {
            let snapshot = document.layout(Viewport::new(60, 20));
            snapshot
                .scroll_containers
                .iter()
                .find(|c| {
                    c.extent.row > c.rect.height
                        && c.node.frame() == bmux_html::models::FrameId::TOP
                })
                .map(|c| (c.rect, c.offset))
                .expect("the iframe scrolls its frame")
        };
        let (rect, before) = frame_offset(&document);
        document
            .dispatch(InputEvent::Wheel {
                point: CellPoint::new(rect.col + 1, rect.row + 1),
                delta_cols: 0,
                delta_rows: 3,
                modifiers: bmux_html::models::Modifiers::default(),
            })
            .unwrap();
        let (_, after) = frame_offset(&document);
        assert!(after.row > before.row, "{before:?} -> {after:?}");
        // Find reaches the frame's text, even what its root has not scrolled to.
        assert_eq!(document.find_all("tall").unwrap().len(), 1);
    }
}

#[cfg(feature = "native")]
#[test]
fn frames_in_pages_from_https_are_kept_from_http() {
    for (base, answer) in [
        ("https://app.test/", "refused"),
        ("http://app.test/", "got it"),
        ("http://localhost:3000/", "got it"),
    ] {
        let document = HtmlEngine::native()
            .with_network(NetworkHooks {
                transport: Some(Arc::new(FrameServer)),
                ..NetworkHooks::default()
            })
            .load(
                "<script>window.log = []; onmessage = (e) => log.push(e.data);</script>
                <iframe src='http://localhost:8080/asks.html'></iframe>",
                Some(base),
                PagePolicy {
                    script: ScriptPolicy::On,
                    network: NetworkPolicy::Allow {
                        hosts: std::collections::BTreeSet::new(),
                    },
                    ..PagePolicy::default()
                },
            )
            .unwrap();
        let _ = document.layout(Viewport::new(40, 10));
        settle(&document);
        assert_eq!(eval(&document, "log.join()"), answer, "{base}");
    }
}
