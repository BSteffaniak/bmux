//! The classes of what scripts get and do not make, and slots for scripts.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::time::Duration;

use bmux_html::models::PagePolicy;
use bmux_html::{Document, HtmlEngine};

fn load(engine: &HtmlEngine, source: &str) -> Document {
    let url = Some("https://page.test/");
    engine.load(source, url, PagePolicy::default()).unwrap()
}

/// Engines with what they are of.
fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "native")]
        HtmlEngine::native(),
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
    ]
}

/// What of `cases` (an object and its class, by JavaScript) does not hold.
const WRONG: &str = "(cases) => cases.filter(([value, name]) => {
    const Class = window[name];
    return typeof Class !== 'function' || Class.name !== name || !(value() instanceof Class);
}).map(([, name]) => name).join()";

#[test]
fn objects_are_of_their_classes() {
    for engine in engines() {
        let page = load(
            &engine,
            "<body><p id=p class=a data-x=1>text</p><table><caption id=c></caption></table>\
             <form id=f><fieldset><legend id=l></legend></fieldset></form>\
             <datalist id=d><option></option></datalist><menu id=m></menu></body>",
        );
        let cases = "[
            [() => document.querySelectorAll('p'), 'NodeList'], [() => p.childNodes, 'NodeList'],
            [() => document.body.children, 'HTMLCollection'], [() => document.forms, 'HTMLCollection'],
            [() => document.getElementsByClassName('a'), 'HTMLCollection'],
            [() => document.getElementsByTagName('p'), 'HTMLCollection'],
            [() => p.attributes, 'NamedNodeMap'], [() => p.attributes[0], 'Attr'],
            [() => p.dataset, 'DOMStringMap'], [() => localStorage, 'Storage'],
            [() => sessionStorage, 'Storage'], [() => location, 'Location'], [() => history, 'History'],
            [() => navigator, 'Navigator'], [() => getSelection(), 'Selection'], [() => window, 'Window'],
            [() => c, 'HTMLTableCaptionElement'], [() => l, 'HTMLLegendElement'],
            [() => d, 'HTMLDataListElement'], [() => m, 'HTMLMenuElement'],
            [() => document.createElement('slot'), 'HTMLSlotElement'],
            [() => new TransitionEvent('a'), 'Event'], [() => new DragEvent('a'), 'MouseEvent'],
        ]";
        assert_eq!(page.evaluate(&format!("({WRONG})({cases})")).unwrap(), "");
        let script = "(() => {
            const all = document.querySelectorAll('p');
            const made = (() => { try { new NodeList(); return 'made'; } catch (e) { return e.name; } })();
            return [all.item(0) === p, all.item(5), all.length, [...all].length, all.map((el) => el.id),
              Object.prototype.toString.call(all), document.forms.namedItem('f') === f, l.form === f, d.options.length,
              p.attributes.getNamedItem('class').value, made, p instanceof NodeList, ({}) instanceof Window,
              new AnimationEvent('a', { animationName: 'spin' }).animationName].join();
        })()";
        assert_eq!(
            page.evaluate(script).unwrap(),
            "true,,1,1,p,[object NodeList],true,true,1,a,TypeError,false,false,spin"
        );
    }
}

/// Scripts put their own functions into the classes of the history and of storage, and what they
/// call there is what was there.
#[test]
fn classes_of_what_there_is_one_of_can_be_changed() {
    for engine in engines() {
        let page = load(&engine, "<body></body>");
        let script = "(() => {
            localStorage.setItem('a', '1');
            const calls = [], { pushState } = History.prototype, { setItem } = Storage.prototype;
            History.prototype.pushState = function (...of) { calls.push('push'); return pushState.apply(this, of); };
            Storage.prototype.setItem = function (...of) { calls.push('set'); return setItem.apply(this, of); };
            history.pushState({ n: 1 }, '', '/b');
            localStorage.setItem('b', '2');
            sessionStorage.setItem('c', '3');
            localStorage.d = '4';
            const own = Object.keys(localStorage).sort().join('+');
            return [calls.join('+'), location.pathname, history.state.n, localStorage.getItem('a'), localStorage.b, localStorage.length,
              sessionStorage.c, sessionStorage.length, own, localStorage.getItem('c'), typeof navigator.userAgent,
              navigator.language].join();
        })()";
        assert_eq!(
            page.evaluate(script).unwrap(),
            "push+set+set,/b,1,1,2,3,3,1,a+b+d,,string,en-US"
        );
    }
}

#[test]
#[cfg(feature = "native")]
fn elements_of_svg_are_of_their_classes() {
    let page = load(
        &HtmlEngine::native(),
        "<body><svg id=s><g id=g><path id=p d='M0 0L3 4'/><circle/><text>a<tspan>b</tspan></text></g>\
         <defs><linearGradient><stop/></linearGradient></defs><title>t</title></svg></body>",
    );
    let script = "(() => {
        const of = (selector) => s.querySelector(selector);
        return [p instanceof SVGPathElement, p instanceof SVGGeometryElement, p instanceof SVGGraphicsElement,
          p instanceof SVGCircleElement, of('circle') instanceof SVGCircleElement, g instanceof SVGGElement,
          of('text') instanceof SVGTextContentElement, of('tspan') instanceof SVGTSpanElement,
          of('linearGradient') instanceof SVGGradientElement, of('stop') instanceof SVGStopElement,
          of('title') instanceof SVGGraphicsElement, p.getTotalLength()].join();
    })()";
    assert_eq!(
        page.evaluate(script).unwrap(),
        "true,true,true,false,true,true,true,true,true,true,false,5"
    );
}

#[test]
#[cfg(feature = "native")]
fn slots_tell_scripts_what_they_show() {
    let page = load(
        &HtmlEngine::native(),
        "<body><div id=host><b id=b slot=x></b>text<i id=i></i></div><div id=other><u id=u></u></div></body>",
    );
    let script = "(() => {
        const root = host.attachShadow({ mode: 'open' });
        root.innerHTML = '<slot name=x></slot><slot></slot><slot name=none><em>fallback</em></slot>';
        const [x, rest, none] = root.querySelectorAll('slot');
        window.heard = [];
        root.addEventListener('slotchange', (ev) => heard.push(ev.target.name || '-'));
        x.onslotchange = () => heard.push('on');
        other.attachShadow({ mode: 'closed' }).innerHTML = '<slot></slot>';
        const ids = (nodes) => nodes.map((node) => node.id || node.nodeName).join('+');
        return [x.name, ids(x.assignedNodes()), ids(rest.assignedNodes()), ids(rest.assignedElements()),
          none.assignedNodes().length, ids(none.assignedNodes({ flatten: true })), b.assignedSlot === x,
          host.childNodes[1].assignedSlot === rest, u.assignedSlot, host.assignedSlot].join();
    })()";
    assert_eq!(
        page.evaluate(script).unwrap(),
        "x,b,#text+i,i,0,EM,true,true,,"
    );
    // (Those that the markup of the tree filled, in the order that they got nodes.)
    page.tick(Duration::from_millis(1)).unwrap();
    let heard = "heard.splice(0).sort().join()";
    assert_eq!(page.evaluate(heard).unwrap(), "-,on,x");
    page.evaluate("i.slot = 'x'; void 0").unwrap();
    assert_eq!(page.evaluate(heard).unwrap(), "-,on,x");
    page.evaluate("b.title = 'x'; b.append('more'); void 0")
        .unwrap();
    assert_eq!(page.evaluate(heard).unwrap(), "");
    page.evaluate("b.remove(); i.remove(); void 0").unwrap();
    assert_eq!(page.evaluate(heard).unwrap(), "on,x");
}
