//! Functions named by their place in a script's tree of functions (script-level realm
//! images, see the crate README's "Realm images").
//!
//! A script's code-cache bytes load to the same tree in every runtime: its top level, the
//! functions in its constants, the constants of their compiled bodies, and so on. A function's
//! path is the constant index at each level; every level below the first is the compiled body
//! of the function above it (a level with bit 31 set is a class definition's constructor). A
//! compiled body has its placeholder's path. An image names a closure's code by its path, and
//! a copy resolves the path in the tree it loaded from the same bytes.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::bytecode::{Const, FunctionCode};

/// A level of a [`CodePath`] naming a class definition's constructor.
const CLASS: u32 = 1 << 31;

/// A function's place in its script's tree (see the module docs).
pub type CodePath = Box<[u32]>;

/// Whether a constant holds a function a closure-making instruction makes.
const fn nested(c: &Const) -> bool {
    matches!(c, Const::Function(_) | Const::Class(_))
}

/// What a script's tree names, by address.
#[derive(Debug, Default)]
pub struct ScriptNames {
    /// Every function instance in the tree (placeholders, those that took their bodies, class
    /// constructors), with its path; the top level has the empty path.
    pub codes: BTreeMap<usize, CodePath>,
    /// The instances in `codes` whose constants are a level of the tree (compiled, and for
    /// one that took its body, a body its bytes hold): the functions nested in them have
    /// paths too, made or not ([`ScriptNames::nested`]).
    pub bodies: std::collections::BTreeSet<usize>,
    /// Every environment layout in a body with a path: that path and the constant's index.
    pub layouts: BTreeMap<usize, CodePath>,
}

/// The path level naming the function constant `index` of `parent` holds (a closure without
/// its function's instance names its function so, below `parent`'s path).
#[must_use]
pub fn nested_step(parent: &FunctionCode, index: usize) -> Option<u32> {
    let step = u32::try_from(index).ok().filter(|i| i & CLASS == 0)?;
    match parent.consts.get(index)? {
        Const::Function(_) => Some(step),
        Const::Class(_) => Some(step | CLASS),
        _ => None,
    }
}

/// Everything `top`'s tree names (see [`ScriptNames`]), through the compiled bodies its bytes
/// hold: every one when `every_body` (bytes just written from the tree), else those it
/// decoded from its bytes (a body compiled from source is not in them).
///
/// The tree is the runtime's instances ([`FunctionCode`]): only functions it instantiated
/// can have made an environment, and a closure's code is an instance or a constant of one.
#[must_use]
pub fn script_names(top: &Rc<FunctionCode>, every_body: bool) -> ScriptNames {
    fn walk(f: &FunctionCode, path: &mut Vec<u32>, out: &mut ScriptNames, every_body: bool) {
        for (j, c) in f.consts.iter().enumerate() {
            if let (Const::Names(layout), Ok(j)) = (c, u32::try_from(j)) {
                let at = path.iter().copied().chain(std::iter::once(j)).collect();
                out.layouts
                    .insert(std::sync::Arc::as_ptr(layout).addr(), at);
            }
        }
        for (i, c) in f.consts.iter().enumerate() {
            if !nested(c) {
                continue;
            }
            let Some(g) = f.nested_made(i) else {
                continue;
            };
            let Ok(i) = u32::try_from(i) else {
                return;
            };
            path.push(if matches!(c, Const::Class(_)) {
                i | CLASS
            } else {
                i
            });
            out.codes.insert(Rc::as_ptr(g).addr(), path.clone().into());
            // A placeholder's instance that took its body: the body's constants are the next
            // level when the body is in the bytes (a copy decodes it; one compiled from
            // source after the bytes were written has no path to its functions). Else a
            // function compiled in one piece with the one around it, or a placeholder still.
            let level = g.placeholder().map_or_else(
                || !g.is_placeholder(),
                |p| every_body || p.lazy.as_ref().is_some_and(|l| l.cached.is_some()),
            );
            if level {
                out.bodies.insert(Rc::as_ptr(g).addr());
                walk(g, path, out, every_body);
            }
            path.pop();
        }
    }
    let mut out = ScriptNames::default();
    out.codes
        .insert(Rc::as_ptr(top).addr(), CodePath::default());
    if !top.is_placeholder() {
        out.bodies.insert(Rc::as_ptr(top).addr());
    }
    walk(top, &mut Vec::new(), &mut out, every_body);
    out
}

/// The environment layout a [`ScriptNames::layouts`] entry names in `top`'s tree.
#[must_use]
pub fn layout_at(
    top: &Rc<FunctionCode>,
    at: &[u32],
    decoded: &mut Decoded,
) -> Option<std::sync::Arc<crate::bytecode::EnvLayout>> {
    let (&j, path) = at.split_last()?;
    let body = body_of(&code_at(top, path, decoded)?, decoded)?;
    match body.consts.get(j as usize)? {
        Const::Names(layout) => Some(std::sync::Arc::clone(layout)),
        _ => None,
    }
}

/// The placeholders whose bodies a path decoded (by address), with what each body was checked
/// to need from its closures' environments. A call of such a placeholder's closure finds its
/// body compiled and checks nothing, so whoever made the closures checks them (see
/// [`Decoded`]'s use in realm images).
pub type Decoded = BTreeMap<usize, std::sync::Arc<crate::code_cache::Checked>>;

/// The compiled body of `f` that a path goes through: itself when compiled in one piece,
/// else its body in the code-cache bytes, decoded now if no call did yet (`None`: compiled
/// from source, which paths never go through, or bytes that do not decode). A body decoded
/// here is verified as on a first call, and what it needs is kept in `decoded`.
///
/// The body may have been decoded by another runtime sharing the code (it is then not decoded
/// again); this runtime's instance takes it here, so its closures are checked here.
fn body_of(f: &Rc<FunctionCode>, decoded: &mut Decoded) -> Option<Rc<FunctionCode>> {
    if !f.is_placeholder() {
        return Some(Rc::clone(f));
    }
    let lazy = f.lazy.as_ref()?;
    lazy.cached.as_ref()?;
    let (c, checked) = lazy.decode()?;
    let (c, checked) = (std::sync::Arc::clone(c), std::sync::Arc::clone(checked));
    f.take_body(c);
    if f.is_placeholder() {
        return None;
    }
    decoded.insert(Rc::as_ptr(f).addr(), checked);
    Some(Rc::clone(f))
}

/// A closure's code for the function at `path` in `top`'s tree (see [`code_at`]): its
/// instance when one was made, else the instance its code is nested in and the constant
/// (no instance is made for a function no call ran).
#[must_use]
pub fn closure_at(
    top: &Rc<FunctionCode>,
    path: &[u32],
    decoded: &mut Decoded,
) -> Option<crate::object::ClosureCode> {
    let Some((&last, parent)) = path.split_last() else {
        return Some(crate::object::ClosureCode::instance(Rc::clone(top)));
    };
    let parent = body_of(&code_at(top, parent, decoded)?, decoded)?;
    let at = (last & !CLASS) as usize;
    if matches!(parent.consts.get(at)?, Const::Class(_)) != (last & CLASS != 0) {
        return None;
    }
    if parent.nested_made(at).is_none()
        && let Some(c) = crate::object::ClosureCode::nested_in(&parent, at)
    {
        return Some(c);
    }
    Some(crate::object::ClosureCode::instance(parent.nested(at)?))
}

/// The compiled body of the function at `path` in `top`'s tree (the code its calls run, see
/// [`code_at`]).
#[must_use]
pub fn body_at(
    top: &Rc<FunctionCode>,
    path: &[u32],
    decoded: &mut Decoded,
) -> Option<Rc<FunctionCode>> {
    body_of(&code_at(top, path, decoded)?, decoded)
}

/// The function at `path` in `top`'s tree (see the module docs), decoding the bodies on the
/// way (kept in `decoded`). `None` when the tree has no such function.
#[must_use]
pub fn code_at(
    top: &Rc<FunctionCode>,
    path: &[u32],
    decoded: &mut Decoded,
) -> Option<Rc<FunctionCode>> {
    let mut node = Rc::clone(top);
    for (k, &step) in path.iter().enumerate() {
        let at = (step & !CLASS) as usize;
        let c = node.consts.get(at)?;
        if matches!(c, Const::Class(_)) != (step & CLASS != 0) {
            return None;
        }
        let g = node.nested(at)?;
        node = if k + 1 == path.len() {
            g
        } else {
            body_of(&g, decoded)?
        };
    }
    Some(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ModuleCodeCache, Runtime, RuntimeOptions};
    use std::cell::RefCell;
    use std::sync::Arc;

    /// A script code cache keeping the last offer of each source.
    #[derive(Default)]
    struct Cache(RefCell<Option<Kept>>);

    /// The kept bytes and source.
    type Kept = (Arc<[u8]>, Arc<str>);

    impl ModuleCodeCache for Cache {
        fn lookup(&self, _: &str) -> Option<Arc<[u8]>> {
            self.0.borrow().as_ref().map(|(b, _)| Arc::clone(b))
        }
        fn lookup_shared(&self, _: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
            self.0.borrow().clone()
        }
        fn store(&self, source: &str, bytes: Vec<u8>) {
            self.store_blob(&Arc::from(source), bytes.into());
        }
        fn store_blob(&self, source: &Arc<str>, bytes: Arc<[u8]>) {
            *self.0.borrow_mut() = Some((bytes, Arc::clone(source)));
        }
    }

    const SCRIPT: &str = "var api = (function () {
        function inner(x) { return function deep() { return x + 1; }; }
        class Point { constructor(x) { this.x = x; } get double() { return this.x * 2; } }
        const unused = () => 'never called';
        return { inner, Point, unused };
    })();
    api.inner(1)() + new api.Point(2).double";

    #[test]
    fn paths_name_the_same_functions_in_every_load() {
        let cache = Rc::new(Cache::default());
        let runtime = || {
            let mut rt = Runtime::new(RuntimeOptions::default());
            rt.set_script_code_cache(Some(Rc::clone(&cache) as Rc<dyn ModuleCodeCache>));
            rt
        };
        // Compiled from source, then offered again with what it compiled.
        let mut first = runtime();
        assert!(
            matches!(first.eval_script(SCRIPT, "t.js"), Ok(crate::Value::Number(n)) if (n - 6.0).abs() < f64::EPSILON)
        );
        drop(first);
        let mut ran = runtime();
        assert!(
            matches!(ran.eval_script(SCRIPT, "t.js"), Ok(crate::Value::Number(n)) if (n - 6.0).abs() < f64::EPSILON)
        );
        let top = ran.cached_code[0].code.clone().unwrap();
        let paths = script_names(&top, false).codes;
        // The top level, the IIFE (its instance took its body) and the functions that ran:
        // the class's constructor and getter, `inner` and `deep` (`unused` never ran, so its
        // closure has no instance and is named below the IIFE's).
        assert_eq!(paths.len(), 6, "{paths:?}");
        // Another load of the same bytes resolves every path to a function at the same place
        // in the source.
        let (bytes, source) = cache.0.borrow().clone().unwrap();
        let mut other = runtime();
        let loaded =
            crate::code_cache::deserialize_shared(&bytes, &mut other.atoms, &source).unwrap();
        let mut names = Vec::new();
        let (mut decoded, mut ran_decoded) = (Decoded::new(), Decoded::new());
        for path in paths.values() {
            let here = code_at(&loaded, path, &mut decoded).unwrap();
            assert_eq!(
                here.span,
                code_at(&top, path, &mut ran_decoded).unwrap().span
            );
            names.push(here.name.to_rust_string());
        }
        assert!(names.iter().any(|n| n == "deep"), "{names:?}");
        assert!(code_at(&loaded, &[999], &mut decoded).is_none());
        // The fresh load decoded the bodies the paths go through (the IIFE's among them),
        // keeping what each needs; the tree that ran had compiled them already.
        assert!(!decoded.is_empty());
        assert!(ran_decoded.is_empty(), "{}", ran_decoded.len());
    }
}
