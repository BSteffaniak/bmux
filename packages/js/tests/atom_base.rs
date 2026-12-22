//! A runtime started from a frozen atom base reuses the base's atoms for every name the base
//! has, including string literals (compile-time constants), instead of interning them again.

use bmux_js::{Runtime, RuntimeOptions};

const PAGE: &str = "var o = { zqxFrozen: 41 }; var k = 'zqxFrozen'; var c = 'zqx' + 'Frozen'; \
    [o[k], k in o, Object.keys(o)[0] === k, ({ [k]: 1 })[c], o[c], 'zqxOnlyALiteral'].join()";

#[test]
fn a_document_after_the_base_froze_interns_nothing_the_base_has() {
    let mut first = Runtime::new(RuntimeOptions::default());
    let v = first.eval_script(PAGE, "page.js").unwrap();
    assert_eq!(first.display_value(&v), "41,true,true,1,41,zqxOnlyALiteral");
    let base = std::sync::Arc::new(first.freeze_atoms());
    let frozen = base.len();
    drop(first);

    // The same page in a later document: its literals and names are all in the base.
    let mut rt = Runtime::new(RuntimeOptions {
        atom_base: Some(base),
        ..RuntimeOptions::default()
    });
    let v = rt.eval_script(PAGE, "page.js").unwrap();
    assert_eq!(rt.display_value(&v), "41,true,true,1,41,zqxOnlyALiteral");
    // A string literal used to get a second atom with the base atom's text.
    assert_eq!(rt.freeze_atoms().len(), frozen, "atoms interned again");
}
