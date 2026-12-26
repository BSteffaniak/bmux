//! The messages between a host and a plugin library stay compatible within one
//! [`PLUGIN_INTERFACE`].
//!
//! `fixtures/interface-N.json` holds messages as the first bmux with interface N
//! wrote them. Libraries built then are still in use, so today's code must read
//! them and must still write all that is in them. When this fails, make the
//! change an addition. Only when that is impossible, raise `PLUGIN_INTERFACE`
//! and add a file for it: every plugin then has to be built again.

use bmux_plugin_sdk::{
    PLUGIN_INTERFACE,
    abi::{NativeOperation, NativeOutcome},
    definition::PluginCreateContext,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

/// What `now` lacks or says differently than `then`; additions are fine.
fn lost(then: &Value, now: &Value, at: &str, found: &mut Vec<String>) {
    match (then, now) {
        (Value::Object(then), Value::Object(now)) => {
            for (key, value) in then {
                lost(
                    value,
                    now.get(key).unwrap_or(&Value::Null),
                    &format!("{at}.{key}"),
                    found,
                );
            }
        }
        (Value::Array(then), Value::Array(now)) if then.len() == now.len() => {
            for (index, (then, now)) in then.iter().zip(now).enumerate() {
                lost(then, now, &format!("{at}[{index}]"), found);
            }
        }
        _ if then == now => {}
        _ => found.push(format!("{at}: {then} became {now}")),
    }
}

fn check<T: Serialize + DeserializeOwned>(then: &Value, at: &str) {
    let read: T = serde_json::from_value(then.clone())
        .unwrap_or_else(|error| panic!("{at} can no longer be read: {error}"));
    let mut found = Vec::new();
    lost(then, &serde_json::to_value(read).unwrap(), at, &mut found);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn messages_of_this_interface_are_still_read_and_written() {
    let path = format!(
        "{}/tests/fixtures/interface-{PLUGIN_INTERFACE}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    check::<PluginCreateContext>(&fixture["create"], "create");
    for message in fixture["operations"].as_array().unwrap() {
        check::<NativeOperation>(message, message["operation"].as_str().unwrap());
    }
    for message in fixture["outcomes"].as_array().unwrap() {
        check::<NativeOutcome>(message, message["outcome"].as_str().unwrap());
    }
}

#[test]
fn a_lost_or_changed_field_is_found_and_an_added_one_is_not() {
    let then = serde_json::json!({"a": 1, "b": {"c": [1]}});
    let changes = |now| {
        let mut found = Vec::new();
        lost(&then, &now, "m", &mut found);
        found.len()
    };
    assert_eq!(
        changes(serde_json::json!({"a": 1, "b": {"c": [1], "d": 2}})),
        0
    );
    assert_eq!(changes(serde_json::json!({"b": {"c": [1]}})), 1);
    assert_eq!(changes(serde_json::json!({"a": 2, "b": {"c": ["1"]}})), 2);
}
