//! Generated counter-notes types against their declared wire form, in JSON
//! and in typed-stable `bmux_codec` frames: `@strict`, `@default`, `json`,
//! `@tag`/`@content` and `@boxed` produce exactly the serde representation BPDL
//! documents.

use bmux_example_counter_plugin_api::counter_notes::v1::{Anchor, Filed, Note};
use serde_json::json;

fn note() -> Note {
    Note {
        text: "peak".into(),
        anchor: Anchor::Span {
            from: 2,
            to: 8,
            step: 3,
        },
        meta: json!({"tool": "probe", "args": [1, -2, 2.5, true, null, {"deep": ["x"]}]}),
        labels: vec!["a".into()],
        priority: 7,
        author: None,
    }
}

#[test]
fn json_spells_the_declared_representation() {
    let filed = Filed::Stored {
        id: 1,
        value: 2,
        note: Box::new(note()),
    };
    assert_eq!(
        serde_json::to_value(&filed).unwrap(),
        json!({
            "status": "stored",
            "detail": {
                "id": 1,
                "value": 2,
                "note": {
                    "text": "peak",
                    "anchor": {"kind": "span", "from": 2, "to": 8, "step": 3},
                    "meta": {"tool": "probe", "args": [1, -2, 2.5, true, null, {"deep": ["x"]}]},
                    "labels": ["a"],
                    "priority": 7,
                    "author": null,
                }
            }
        })
    );
    assert_eq!(
        serde_json::to_value(Anchor::Current).unwrap(),
        json!({"kind": "current"})
    );
    let text = serde_json::to_string(&filed).unwrap();
    assert_eq!(serde_json::from_str::<Filed>(&text).unwrap(), filed);
}

#[test]
fn json_fills_defaults_and_refuses_what_the_note_does_not_declare() {
    let bare: Note = serde_json::from_value(json!({"text": "bare"})).unwrap();
    assert_eq!(
        bare,
        Note {
            text: "bare".into(),
            anchor: Anchor::Current,
            meta: serde_json::Value::Null,
            labels: vec!["counter".into()],
            priority: 0,
            author: None,
        }
    );
    let span: Anchor = serde_json::from_value(json!({"kind": "span", "from": 1, "to": 2})).unwrap();
    assert_eq!(
        span,
        Anchor::Span {
            from: 1,
            to: 2,
            step: 1
        }
    );
    let unknown = serde_json::from_value::<Note>(json!({"text": "x", "extra": 1})).unwrap_err();
    assert!(
        unknown.to_string().contains("unknown field `extra`"),
        "{unknown}"
    );
    let missing = serde_json::from_value::<Note>(json!({"priority": 1})).unwrap_err();
    assert!(
        missing.to_string().contains("missing field `text`"),
        "{missing}"
    );
    let unknown = serde_json::from_value::<Anchor>(json!({"kind": "at", "value": 1, "extra": 2}))
        .unwrap_err();
    assert!(
        unknown.to_string().contains("unknown field `extra`"),
        "{unknown}"
    );
    // Not strict: the outcome tolerates additions.
    let filed: Filed = serde_json::from_value(
        json!({"status": "rejected", "detail": {"reason": "no", "later": true}}),
    )
    .unwrap();
    assert_eq!(
        filed,
        Filed::Rejected {
            reason: "no".into()
        }
    );
}

#[test]
fn typed_stable_frames_round_trip_and_refuse_alike() {
    #[derive(serde::Serialize)]
    struct Smuggled {
        text: &'static str,
        smuggled: bool,
    }

    let filed = Filed::Stored {
        id: 9,
        value: 4,
        note: Box::new(note()),
    };
    let bytes = bmux_codec::to_typed_vec(&filed).unwrap();
    assert_eq!(
        bmux_codec::from_typed_bytes::<Filed>(&bytes).unwrap(),
        filed
    );
    for anchor in [
        Anchor::Current,
        Anchor::At { value: 5 },
        Anchor::Span {
            from: 1,
            to: 3,
            step: 2,
        },
    ] {
        let bytes = bmux_codec::to_typed_vec(&anchor).unwrap();
        assert_eq!(
            bmux_codec::from_typed_bytes::<Anchor>(&bytes).unwrap(),
            anchor
        );
    }

    let bytes = bmux_codec::to_typed_vec(&Smuggled {
        text: "x",
        smuggled: true,
    })
    .unwrap();
    let refused = bmux_codec::from_typed_bytes::<Note>(&bytes).unwrap_err();
    assert!(
        refused.to_string().contains("unknown field `smuggled`"),
        "{refused}"
    );
}
