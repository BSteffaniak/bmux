//! Code offered to code caches while a runtime lives, and bodies picked up from later offers
//! (track J5).
//!
//! A runtime offers a script's code again when it drops, if functions in it were compiled
//! from source since it loaded (their bodies were not in its bytes). A long-lived runtime (a
//! tab) may never drop, so [`Runtime::offer_compiled_code`] offers it while the runtime
//! lives, paced by how much it compiled since its last offer, and clears the marks so the
//! drop does not write the same code again.
//!
//! The other side: a runtime about to compile from source a function whose body its bytes
//! lack asks the cache for later bytes of the same source ([`super::ModuleCodeCache::latest`])
//! and, when another runtime offered them with that body, decodes it from there instead. The
//! later bytes load to the same tree (the same compile), so the function is found by its path
//! ([`super::code_paths`]); the body is verified and checked against the closure's
//! environment as any decoded body.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use super::Runtime;
use super::code_paths::{CodePath, Decoded, code_at, script_names};
use crate::bytecode::FunctionCode;

/// The later bytes of one script a runtime picks bodies up from.
pub struct Pickup {
    /// The script's source (its shared copy's address).
    source: usize,
    /// The bytes the runtime's own tree was loaded from.
    loaded: Option<Arc<[u8]>>,
    /// The later bytes, and the tree they load to.
    latest: Option<(Arc<[u8]>, Rc<FunctionCode>)>,
    /// The paths of the runtime's own tree and the later one (made again when a function is
    /// not in them).
    paths: BTreeMap<usize, CodePath>,
    /// Functions looked for and not found since (not looked for again).
    missed: std::collections::BTreeSet<usize>,
}

impl Runtime {
    /// Offers to their code caches the scripts and modules in which functions were compiled
    /// from source since they loaded or were last offered, once at least `min_bytes` of
    /// source was compiled since the last offer (writing a script costs about as much as a
    /// cache lookup of it saves, so small growth waits); the drop then writes only what is
    /// compiled after. Returns whether it offered.
    ///
    /// The bytes are written while the heap lives (a drop frees it first): the document's
    /// peak can grow by the bytes of its largest script.
    pub fn offer_compiled_code(&mut self, min_bytes: usize) -> bool {
        if self.compiled_since_offer < min_bytes.max(1) {
            return false;
        }
        let mut offered = false;
        for c in &self.cached_code {
            let (code, info) = if let Some(code) = &c.code {
                (Rc::clone(code), None)
            } else {
                let Some(m) = self.modules.records.get(c.module) else {
                    continue;
                };
                (m.code.clone(), Some(m.info.clone()))
            };
            let Some(source) = code.source() else {
                continue;
            };
            if !self
                .lazy_compiled_sources
                .contains(&(Arc::as_ptr(source).cast::<u8>() as usize))
            {
                continue;
            }
            let bytes = info.as_ref().map_or_else(
                || crate::code_cache::serialize_shared(&code, &self.atoms),
                |info| crate::code_cache::serialize_module_shared(&code, info, &self.atoms),
            );
            if let Some(bytes) = bytes {
                c.cache.store_blob(source, bytes);
                offered = true;
            }
        }
        // Written (or not writable: a placeholder's damaged body): the drop has nothing new.
        self.lazy_compiled_sources.clear();
        self.compiled_since_offer = 0;
        offered
    }

    /// The body of `code` (a placeholder of a script loaded from code-cache bytes that lack
    /// its body) from later bytes of its script another runtime offered, decoded and verified
    /// with what it was checked to need (see the module docs); `None` when there are none,
    /// or they lack it too.
    pub(crate) fn pick_up(
        &mut self,
        code: &FunctionCode,
    ) -> Option<(Rc<FunctionCode>, Arc<crate::code_cache::Checked>)> {
        if !code.script.from_cache {
            return None;
        }
        let source = Arc::clone(code.source()?);
        let at = Arc::as_ptr(&source).cast::<u8>() as usize;
        // The runtime's own tree of that script, and the cache it came from.
        let (cache, top) = self.cached_code.iter().find_map(|c| {
            let top = c.code.as_ref()?;
            let same = top
                .source()
                .is_some_and(|s| Arc::as_ptr(s).cast::<u8>() as usize == at);
            same.then(|| (Rc::clone(&c.cache), Rc::clone(top)))
        })?;
        let latest = cache.latest(&source)?;
        let found = self.pickups.iter().position(|p| p.source == at);
        let index = found.unwrap_or_else(|| {
            self.pickups.push(Pickup {
                source: at,
                loaded: crate::code_cache::bytes_of(&top),
                latest: None,
                paths: BTreeMap::new(),
                missed: std::collections::BTreeSet::new(),
            });
            self.pickups.len() - 1
        });
        if self.pickups[index]
            .loaded
            .as_ref()
            .is_some_and(|l| Arc::ptr_eq(l, &latest))
        {
            return None;
        }
        let stale = self.pickups[index]
            .latest
            .as_ref()
            .is_none_or(|(b, _)| !Arc::ptr_eq(b, &latest));
        if stale {
            let tree = crate::code_cache::deserialize_shared(&latest, &mut self.atoms, &source)?;
            let p = &mut self.pickups[index];
            p.latest = Some((latest, tree));
            p.paths.clear();
            p.missed.clear();
        }
        let addr = std::ptr::from_ref(code).addr();
        let p = &mut self.pickups[index];
        let (_, tree) = p.latest.as_ref()?;
        let tree = Rc::clone(tree);
        if !p.paths.contains_key(&addr) {
            if !p.missed.insert(addr) {
                return None;
            }
            // Functions made since the paths were taken (bodies compiled or picked up
            // meanwhile, in either tree).
            p.paths = script_names(&top, true).codes;
            for (a, path) in script_names(&tree, true).codes {
                p.paths.entry(a).or_insert(path);
            }
        }
        let path = p.paths.get(&addr)?.clone();
        let placeholder = code_at(&tree, &path, &mut Decoded::new())?;
        let lazy = placeholder.lazy.as_ref()?;
        let body = lazy.cached.as_ref()?;
        let decoding = crate::probe::phase(crate::probe::Phase::LazyDecode);
        let decoded = body.decode();
        drop(decoding);
        // The same function, at the same place in the same source.
        let (c, checked) = decoded.filter(|(c, _)| c.span == code.span && c.lazy.is_none())?;
        // Kept in the later tree too, so the functions made in it have paths there.
        let _ = lazy.compiled.set(Rc::clone(&c));
        Some((c, checked))
    }
}
