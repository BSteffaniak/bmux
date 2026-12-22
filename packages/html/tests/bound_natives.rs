//! The web platform's natives and bindings on bmux_js are bound functions (no closure each,
//! their state read from the realm, methods made on first access). A page sees them as it
//! saw the closures they replace (the expected strings are those closures' results): on
//! first access, under feature detection and property inspection, after deletion and
//! redefinition, in frames, and under GC stress (`BMUX_JS_GC_STRESS`).

#![cfg(all(feature = "bmux_js", feature = "native"))]

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

fn load(source: &str) -> bmux_html::Document {
    let document = HtmlEngine::native()
        .load(source, Some("https://app.test/"), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    document
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

/// What a page sees of its bound members: reflected attributes, event handler properties
/// and the prototype methods the bindings install.
const PROBE: &str = r"
    const a = document.createElement('a');
    document.body.appendChild(a);
    const out = [];
    const d = Object.getOwnPropertyDescriptor(HTMLAnchorElement.prototype, 'target');
    const h = Object.getOwnPropertyDescriptor(Node.prototype, 'onclick');
    const m = Object.getOwnPropertyDescriptor(Node.prototype, 'appendChild');
    out.push('target' in a, typeof a.target, a.target === '', typeof d.get, typeof d.set,
      d.get.name, d.set.name, d.get.length, d.set.length, d.enumerable, d.configurable);
    a.target = '_blank';
    out.push(a.target, a.getAttribute('target'));
    out.push('onclick' in a, typeof a.onclick, a.onclick, typeof h.get, h.get.name, h.set.length,
      h.enumerable, h.configurable);
    let clicked = 0;
    a.onclick = () => { clicked++; };
    a.click();
    out.push(typeof a.onclick, clicked);
    a.onclick = null;
    a.click();
    out.push(a.onclick, clicked);
    out.push(typeof m.value, m.writable, m.enumerable, m.configurable, m.value.name,
      m.value.length, 'value' in m);
    delete HTMLAnchorElement.prototype.target;
    out.push(a.target, 'target' in a);
    Object.defineProperty(HTMLAnchorElement.prototype, 'target', d);
    out.push(a.target);
    const append = Node.prototype.appendChild;
    delete Node.prototype.appendChild;
    out.push(typeof a.appendChild);
    Node.prototype.appendChild = append;
    a.appendChild(document.createTextNode('x'));
    out.push(a.textContent, append === Node.prototype.appendChild,
      a.appendChild === document.body.appendChild);
    const input = document.createElement('input');
    input.disabled = true;
    out.push(input.disabled, input.hasAttribute('disabled'));
    input.disabled = false;
    out.push(input.disabled, input.hasAttribute('disabled'));
    out.join();
";

const EXPECTED: &str = "true,string,true,function,function,target,target,0,1,false,true,\
_blank,_blank,true,object,,function,onclick,1,false,true,function,1,,1,function,true,false,\
true,appendChild,1,true,,false,_blank,undefined,x,true,true,true,true,false,false";

#[test]
fn bound_members_behave_alike_on_first_access_and_after_redefinition() {
    let document = load("<body><p>hi</p></body>");
    assert_eq!(eval(&document, PROBE), EXPECTED);
}

#[test]
fn bound_members_of_a_frame_read_the_frame_document() {
    let document =
        load(r#"<body><iframe id=f srcdoc="<p id=q>inner</p>"></iframe><p id=q>outer</p></body>"#);
    assert_eq!(
        eval(
            &document,
            "const w = document.getElementById('f').contentWindow;
             const inner = w.document.createElement('a');
             inner.target = 'in';
             w.document.body.appendChild(inner);
             const outer = document.createElement('a');
             outer.target = 'out';
             [w.document.getElementById('q').textContent, document.getElementById('q').textContent,
              inner.target, outer.target, inner.getAttribute('target'),
              w.HTMLAnchorElement !== HTMLAnchorElement,
              Object.getOwnPropertyDescriptor(w.HTMLAnchorElement.prototype, 'target').get
                !== Object.getOwnPropertyDescriptor(HTMLAnchorElement.prototype, 'target').get,
              w.document.body.lastChild === inner].join()"
        ),
        "inner,outer,in,out,in,true,true,true"
    );
    assert_eq!(eval(&document, PROBE), EXPECTED);
}
