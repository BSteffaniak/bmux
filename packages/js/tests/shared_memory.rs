//! Runtimes on several threads with the memory of one `SharedArrayBuffer`.

use std::sync::Arc;

use bmux_js::shared::SharedBytes;
use bmux_js::{Runtime, RuntimeOptions, Value};

/// What `code` gives in a runtime of its own, as a string, with `shared` as `memory`.
fn run(shared: &Arc<SharedBytes>, code: &str) -> String {
    let mut rt = Runtime::new(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    });
    let memory = rt.new_shared_array_buffer(Arc::clone(shared)).unwrap();
    assert!(Arc::ptr_eq(&rt.shared_bytes_of(&memory).unwrap(), shared));
    rt.set_global("memory", memory);
    match rt.eval_script(&format!("String({code})"), "shared.js") {
        Ok(Value::String(text)) => rt.string_text(text),
        other => panic!("{other:?}"),
    }
}

#[test]
fn threads_change_the_same_bytes() {
    let shared = Arc::new(SharedBytes::new(16, None));
    let code = "(() => { const all = new Int32Array(memory);
        for (let i = 0; i < 2000; i++) { Atomics.add(all, 0, 1); Atomics.sub(all, 1, 2); }
        return all[2]; })()";
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| assert_eq!(run(&shared, code), "0"));
        }
    });
    assert_eq!(run(&shared, "new Int32Array(memory)"), "6000,-12000,0,0");
}

#[test]
fn a_thread_waits_until_another_wakes_it() {
    let shared = Arc::new(SharedBytes::new(8, None));
    std::thread::scope(|scope| {
        let waits = scope.spawn(|| run(&shared, "Atomics.wait(new Int32Array(memory), 1, 0)"));
        let wake = "(() => { const all = new Int32Array(memory);
            while (Atomics.notify(all, 1) === 0); return 'woken'; })()";
        assert_eq!(run(&shared, wake), "woken");
        assert_eq!(waits.join().unwrap(), "ok");
    });
}
