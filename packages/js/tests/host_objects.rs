//! Host objects (an internal slot the embedder reads) and the embedder's weak table.

use bmux_js::{Runtime, RuntimeOptions, Value};

#[test]
fn host_objects_carry_their_slot_and_behave_as_objects() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let proto = rt
        .eval_script("({ greet() { return 'hi ' + this.n; } })", "proto.js")
        .unwrap();
    let wrapper = rt.new_host_object(Some(&proto), 7, 0xdead_beef);
    assert_eq!(rt.host_object(&wrapper), Some((7, 0xdead_beef)));
    assert_eq!(rt.host_object(&Value::Undefined), None);
    rt.set_global("w", wrapper);
    let v = rt
        .eval_script(
            "w.n = 3; [typeof w, w.greet(), Object.keys(w).join()].join()",
            "use.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "object,hi 3,n");
}

#[test]
fn the_weak_table_forgets_collected_objects_and_reports_their_keys() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    for key in 0..4_u64 {
        let wrapper = rt.new_host_object(None, 1, key);
        rt.set_host_wrapper(key, &wrapper);
    }
    // Key 2's object stays reachable from script.
    let kept = rt.host_wrapper(2).expect("still there before a collection");
    rt.set_global("kept", kept);
    // Values handed to the host stay rooted until its next entry point.
    let _ = rt.eval_script("0", "entry.js").unwrap();
    rt.collect_garbage();
    let mut freed = rt.take_freed_host_keys();
    freed.sort_unstable();
    assert_eq!(freed, vec![0, 1, 3]);
    assert!(rt.host_wrapper(0).is_none());
    let kept = rt.host_wrapper(2).expect("a reachable object stays");
    assert_eq!(rt.host_object(&kept), Some((1, 2)));
    assert!(rt.take_freed_host_keys().is_empty());
    rt.remove_host_wrapper(2);
    assert!(rt.host_wrapper(2).is_none());
}

#[test]
fn the_weak_table_survives_gc_stress() {
    let mut rt = Runtime::new(RuntimeOptions {
        protect_uncommitted_heap: true,
        ..RuntimeOptions::default()
    });
    rt.set_gc_interval(Some(4096));
    let mut live = Vec::new();
    for key in 0..2000_u64 {
        let wrapper = rt.new_host_object(None, 1, key);
        rt.set_host_wrapper(key, &wrapper);
        if key % 100 == 0 {
            live.push(rt.persist(wrapper));
        }
        // Allocate so collections run while entries come and go.
        let _ = rt
            .eval_script("[1, 2, 3].map(String).join()", "churn.js")
            .unwrap();
    }
    rt.collect_garbage();
    for key in (0..2000_u64).step_by(100) {
        let w = rt.host_wrapper(key).expect("persisted wrappers stay");
        assert_eq!(rt.host_object(&w), Some((1, key)));
    }
    let freed = rt.take_freed_host_keys();
    assert!(freed.len() > 1000, "{}", freed.len());
    assert!(freed.iter().all(|k| k % 100 != 0));
    drop(live);
}
