//! Generated code builds without warnings where a build script's output is
//! `include!`d (lints a proc macro's expansion never reports, such as
//! `unused_variables`, apply here), and Rust keywords stay usable BPDL names.
//! The module is generated from `fixtures/keywords.bpdl` by `build.rs`: an
//! interface whose only operation streams, and keywords as operation, field,
//! case, type and interface names.

// Denied, so a warning in the generated code fails this test's build. A
// private fixture module leaves the generated API and its re-exports unused,
// the only warnings allowed.
#[deny(warnings)]
#[allow(dead_code, unused_imports)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/keywords.rs"));
}

use generated::r#type::{Mode, Self_, Step};

#[test]
fn keyword_names_keep_their_bpdl_wire_names() {
    let value = Self_ {
        self_: 1,
        r#type: "t".to_owned(),
        r#move: Mode::Continue,
        super_: Some(Step::Continue {
            self_: 2,
            r#type: "u".to_owned(),
        }),
    };
    let json = serde_json::to_value(&value).expect("serialize");
    assert_eq!(
        json,
        serde_json::json!({
            "self": 1,
            "type": "t",
            "move": "continue",
            "super": { "continue": { "self": 2, "type": "u" } },
        })
    );
    assert_eq!(
        serde_json::from_value::<Self_>(json).expect("deserialize"),
        value
    );
    assert_eq!(
        serde_json::to_value(Mode::Self_).expect("serialize"),
        serde_json::json!("self")
    );
    assert_eq!(
        serde_json::to_value(Step::Self_(3)).expect("serialize"),
        serde_json::json!({ "self": 3 })
    );
    assert_eq!(
        serde_json::to_value(Step::Break).expect("serialize"),
        serde_json::json!("break")
    );
    let request = generated::r#type::client::ContinueRequest {
        self_: 4,
        r#loop: value,
    };
    let json = serde_json::to_value(&request).expect("serialize");
    assert_eq!(json["self"], 4);
    assert_eq!(json["loop"]["self"], 1);
}

#[test]
fn keyword_operations_keep_their_bpdl_operation_ids() {
    assert_eq!(generated::r#type::OP_CONTINUE.as_str(), "continue");
    assert_eq!(generated::r#type::OP_CRATE.as_str(), "crate");
    assert_eq!(generated::r#type::OP_MATCH.as_str(), "match");
    assert_eq!(generated::r#type::INTERFACE_ID.as_str(), "type");
    assert_eq!(generated::watcher::OP_WATCH.as_str(), "watch");
}
