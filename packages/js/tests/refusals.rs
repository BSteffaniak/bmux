//! What a script is told when an object does not take, lose or define a property, and when JSON is
//! no JSON or cannot be made.

use bmux_js::{Runtime, RuntimeOptions};

/// One case overflows it.
const STACK: usize = 16 * 1024 * 1024;

/// `refusals.txt` is what Node 24 has for `refusals.js`.
#[test]
fn messages_and_places_are_those_of_node() {
    // The messages name the file.
    compare(
        "refusals.js",
        include_str!("refusals.js"),
        include_str!("refusals.txt"),
    );
}

/// `json_messages.txt` is what Node 24 has for `json_messages.js`.
#[test]
fn messages_of_json_are_those_of_node() {
    compare(
        "json_messages.js",
        include_str!("json_messages.js"),
        include_str!("json_messages.txt"),
    );
}

fn compare(name: &'static str, script: &'static str, expected: &str) {
    let run = move || {
        bmux_js::stack::set_thread_stack(STACK);
        let mut rt = Runtime::new(RuntimeOptions::default());
        let said = rt.eval_script(script, name);
        rt.display_value(&said.unwrap())
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
    let said = thread.unwrap().join().unwrap();
    let expected = expected.trim_end();
    for (said, expected) in said.lines().zip(expected.lines()) {
        assert_eq!(said, expected);
    }
    assert_eq!(said.lines().count(), expected.lines().count());
}
