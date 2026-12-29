//! Scripts that were compiled, kept for the next one of the same text ([`KeptScripts`]).

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use super::{CompiledScript, Runtime};
use crate::bytecode::{Placement, Script};

/// The most that the kept scripts may take, when the heap has no bound or a large one.
const MOST: usize = 64 << 20;

/// What [`Runtime::compile_kept_script`] compiled, the last used ones: test runners make a script
/// of each module again for every file of tests.
///
/// Their code grows after they are used, when functions are first called. So they are weighed
/// again whenever much was compiled since.
#[derive(Debug, Default)]
pub(super) struct KeptScripts {
    /// By a hash of all that makes them the same.
    kept: BTreeMap<u64, Kept>,
    /// Their keys by the last use.
    by_use: BTreeMap<u64, u64>,
    /// Counts the uses.
    now: u64,
    /// What they weighed when last weighed.
    weight: usize,
    /// [`Runtime::noted_bytes`] then.
    noted: u64,
}

#[derive(Debug)]
struct Kept {
    script: CompiledScript,
    used: u64,
}

fn key(source: &str, name: &str, placement: Option<&Placement>) -> u64 {
    let mut hasher = DefaultHasher::new();
    (source, name).hash(&mut hasher);
    if let Some(placement) = placement {
        (placement.lines, placement.columns, &placement.referrer).hash(&mut hasher);
    }
    hasher.finish()
}

/// The key of a script that was compiled from its text.
fn key_of(script: &Script) -> u64 {
    let source = script.source.as_deref().unwrap_or_default();
    key(source, &script.name, script.placement.as_deref())
}

impl KeptScripts {
    pub(super) fn get(
        &mut self,
        source: &Arc<str>,
        name: &str,
        placement: Option<&Placement>,
    ) -> Option<CompiledScript> {
        let key = key(source, name, placement);
        let kept = self.kept.get_mut(&key)?;
        let script = kept.script.script();
        if script.source.as_ref() != Some(source)
            || *script.name != *name
            || script.placement.as_deref() != placement
        {
            return None;
        }
        self.now += 1;
        self.by_use.remove(&kept.used);
        self.by_use.insert(self.now, key);
        kept.used = self.now;
        Some(kept.script.clone())
    }

    pub(super) fn keep(&mut self, script: &CompiledScript) {
        let key = key_of(script.script());
        self.remove(key);
        self.now += 1;
        let kept = Kept {
            script: script.clone(),
            used: self.now,
        };
        self.by_use.insert(kept.used, key);
        self.kept.insert(key, kept);
    }

    fn remove(&mut self, key: u64) {
        if let Some(kept) = self.kept.remove(&key) {
            self.by_use.remove(&kept.used);
        }
    }

    /// Drops all, and says whether there were any.
    pub(super) fn clear(&mut self) -> bool {
        self.by_use.clear();
        self.weight = 0;
        !std::mem::take(&mut self.kept).is_empty()
    }

    /// How many are kept.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.kept.len()
    }
}

impl Runtime {
    /// Drops the scripts not used for longest where the kept ones take too much memory.
    pub(super) fn bound_kept_scripts(&mut self) {
        let most = self.max_heap.map_or(MOST, |max| (max / 16).min(MOST));
        // All that was compiled since may be theirs.
        let since = usize::try_from(self.noted_bytes - self.kept_scripts.noted);
        let since = since.unwrap_or(usize::MAX);
        let room = most.saturating_sub(self.kept_scripts.weight);
        if since <= room.max(most / 16) {
            return;
        }
        let scripts = &self.scripts;
        let weight = |kept: &Kept| {
            let address = std::ptr::from_ref(kept.script.script()).addr();
            scripts.get(&address).map_or(0, |(_, bytes)| *bytes)
        };
        let store = &mut self.kept_scripts;
        // One that is too large for itself pushes no others out.
        let large: Vec<u64> = store
            .kept
            .iter()
            .filter(|(_, kept)| weight(kept) > most)
            .map(|(key, _)| *key)
            .collect();
        for key in large {
            store.remove(key);
        }
        let mut sum: usize = store.kept.values().map(weight).sum();
        while sum > most
            && let Some((_, &key)) = store.by_use.first_key_value()
        {
            sum -= store.kept.get(&key).map_or(0, weight);
            store.remove(key);
        }
        store.weight = sum;
        store.noted = self.noted_bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimeOptions;

    /// A function with some code, which is compiled when it is called.
    fn text(name: &str) -> Arc<str> {
        let lines: String = (0..200)
            .map(|i| format!("a = [a, {i}.5, '{name}{i}', b?.c{i}];\n"))
            .collect::<Vec<_>>()
            .concat();
        Arc::from(format!(
            "(function (b) {{ let a; {lines} return a.length; }})"
        ))
    }

    fn runtime(max_heap_bytes: Option<usize>) -> Runtime {
        Runtime::new(RuntimeOptions {
            max_heap_bytes,
            ..RuntimeOptions::default()
        })
    }

    fn call(rt: &mut Runtime, text: &Arc<str>) {
        let script = rt.compile_kept_script(text, "kept.js", None).unwrap();
        let function = rt.run_compiled_script(&script).unwrap();
        let undefined = crate::Value::Undefined;
        rt.call_function(&function, &undefined, &[]).unwrap();
    }

    #[test]
    fn the_same_text_name_and_place_is_the_same_script() {
        let mut rt = runtime(None);
        let text = text("a");
        let lower = Arc::new(Placement {
            lines: 1,
            ..Placement::default()
        });
        let mut compile = |name: &str, placement: Option<&Arc<Placement>>| {
            // Another copy of the text.
            let text = Arc::from(&*text);
            let script = rt.compile_kept_script(&text, name, placement.cloned());
            std::ptr::from_ref(script.unwrap().script()).addr()
        };
        let first = compile("a", None);
        assert_eq!(compile("a", None), first);
        let others = [compile("b", None), compile("a", Some(&lower))];
        assert!(!others.contains(&first) && others[0] != others[1]);
        assert_eq!(compile("a", Some(&lower)), others[1]);
        assert_eq!(compile("a", None), first);
    }

    #[test]
    fn what_functions_compile_later_counts() {
        const HEAP: usize = 32 << 20;
        let mut rt = runtime(Some(HEAP));
        let texts: Vec<_> = (0..400).map(|i| text(&format!("n{i}x"))).collect();
        let used = |text: &Arc<str>| Arc::strong_count(text) > 1;
        for text in &texts {
            call(&mut rt, text);
            // This one is in use all the time.
            call(&mut rt, &texts[0]);
        }
        let store = &rt.kept_scripts;
        assert!(store.len() > 5 && store.len() < 300, "{}", store.len());
        let bytes: usize = store
            .kept
            .values()
            .map(|kept| rt.scripts[&std::ptr::from_ref(kept.script.script()).addr()].1)
            .sum();
        // (Weighed again after a sixteenth of the bound at the latest.)
        let most = HEAP / 16;
        assert!(bytes > most / 2 && bytes <= most + most / 8, "{bytes}");
        let last = texts.len() - 1;
        assert!(used(&texts[0]) && used(&texts[last]) && !used(&texts[1]));
    }

    #[test]
    fn a_full_heap_drops_them() {
        let mut rt = runtime(Some(64 << 20));
        let texts: Vec<_> = (0..20).map(|i| text(&format!("n{i}x"))).collect();
        for text in &texts {
            call(&mut rt, text);
        }
        let fill = |rt: &mut Runtime, megabytes| {
            let code =
                format!("for (let i = 0; i < {megabytes}; i++) all.push(new Uint8Array(1 << 20))");
            rt.eval_script(&code, "fill.js").unwrap();
        };
        rt.eval_script("var all = []", "all.js").unwrap();
        fill(&mut rt, 40);
        assert_eq!(rt.kept_scripts.len(), texts.len());
        fill(&mut rt, 20);
        assert_eq!(rt.kept_scripts.len(), 0);
        rt.collect_garbage();
        assert!(texts.iter().all(|text| Arc::strong_count(text) == 1));
        // They are compiled again.
        call(&mut rt, &texts[0]);
    }

    #[test]
    fn instances_count_for_the_heap_while_they_live() {
        let mut rt = runtime(None);
        let text = text("a");
        let script = rt.compile_kept_script(&text, "kept.js", None).unwrap();
        let live = |rt: &Runtime| rt.instance_bytes();
        call(&mut rt, &text);
        rt.eval_script("0", "clear.js").unwrap();
        rt.collect_garbage();
        rt.collect_garbage();
        assert_eq!(live(&rt), 0);
        let mut functions = Vec::new();
        for _ in 0..10 {
            let function = rt.run_compiled_script(&script).unwrap();
            let undefined = crate::Value::Undefined;
            rt.call_function(&function, &undefined, &[]).unwrap();
            functions.push(rt.root_table().root(function));
        }
        let ten = live(&rt);
        assert!(
            ten > 10 * 200 * size_of::<crate::bytecode::IcEntry>(),
            "{ten}"
        );
        drop(functions.split_off(5));
        rt.eval_script("0", "clear.js").unwrap();
        rt.collect_garbage();
        rt.collect_garbage();
        let five = live(&rt);
        assert!(five * 2 <= ten && five * 5 > ten * 2, "{five} of {ten}");
        assert_eq!(functions.len(), 5);
    }
}
