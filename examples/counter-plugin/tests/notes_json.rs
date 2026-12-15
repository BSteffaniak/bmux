//! JSON calls to the counter-notes contract, bundled and as a real dylib,
//! under `TestHost`, converted through the contract the plugin's own
//! manifest carries (`bmux_plugin_schema::json_bridge`): what `bmux plugin
//! invoke` and other generic JSON callers do. The bridge applies the
//! contract's defaults and tags, the provider sees exactly what a generated
//! client would send, and whatever the contract refuses never reaches it.

use bmux_example_counter_plugin_api::counter_notes;
use bmux_plugin_schema::json_bridge::{ManifestService, manifest_service};
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{TypedDispatchClient as _, service_contract};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use serde_json::{Value, json};

/// One JSON call: the manifest's contract encodes it, the host routes the
/// checked frame, and the contract decodes the answer.
async fn invoke(
    host: &TestHost,
    service: &ManifestService,
    operation: &str,
    request: &Value,
) -> Result<Value, String> {
    let payload = service
        .schema
        .encode_request(operation, request)
        .map_err(|error| format!("refused: {error}"))?;
    let frame = service_contract::encode(&service.schema.interface_id, &service.contract, &payload)
        .map_err(|error| error.to_string())?;
    let kind = match service.kind {
        bmux_plugin_schema::ir::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
        _ => bmux_ipc::InvokeServiceKind::Command,
    };
    let response = host
        .services()
        .invoke_service_raw(
            &service.capability,
            kind,
            &service.schema.interface_id,
            operation,
            frame,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    let accepted =
        service_contract::decode_response(&response).map_err(|error| error.to_string())?;
    service
        .schema
        .decode_response(operation, accepted)
        .map_err(|error| error.to_string())
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?;
    let manifest = host
        .manifest("example.counter")
        .expect("the plugin declares its manifest")
        .to_owned();
    let notes = manifest_service(&manifest, "counter-notes/v1").expect("notes schema");
    assert_eq!(notes.contract, counter_notes::SERVICE_CONTRACT);
    assert_eq!(notes.capability, "example.counter.write");

    // Absent defaults take the contract's values, the internal tag picks the
    // case, and the answer comes back adjacently tagged.
    let filed = invoke(
        &host,
        &notes,
        "annotate",
        &json!({"note": {"text": "peak", "anchor": {"kind": "span", "from": 2, "to": 8},
                         "meta": {"tool": "probe", "args": [1, 2.5, null]}}}),
    )
    .await
    .unwrap();
    assert_eq!(
        filed,
        json!({"status": "stored", "detail": {"id": 1, "value": 2, "note": {
            "text": "peak",
            "anchor": {"kind": "span", "from": 2, "to": 8, "step": 1},
            "meta": {"tool": "probe", "args": [1, 2.5, null]},
            "labels": ["counter"],
            "priority": 0,
            "author": null,
        }}})
    );
    let rejected = invoke(&host, &notes, "annotate", &json!({"note": {"text": " "}}))
        .await
        .unwrap();
    assert_eq!(
        rejected,
        json!({"status": "rejected", "detail": {"reason": "a note needs text"}})
    );
    // The lenient envelope steps over a parameter it does not declare.
    let newer = invoke(
        &host,
        &notes,
        "annotate",
        &json!({"note": {"text": "newer", "anchor": {"kind": "current"}}, "hint": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        newer["detail"]["note"]["anchor"],
        json!({"kind": "current"})
    );

    // The strict note and anchor refuse before anything is sent.
    for (request, reason) in [
        (
            json!({"note": {"text": "x", "smuggled": true}}),
            "unknown field `smuggled`",
        ),
        (json!({"note": {"priority": 1}}), "missing field `text`"),
        (
            json!({"note": {"text": "x", "anchor": {"kind": "span", "from": 1, "to": 2, "smuggled": 3}}}),
            "unknown field `smuggled`",
        ),
        (
            json!({"note": {"text": "x", "anchor": {"kind": "later"}}}),
            "unknown case `later`",
        ),
        (
            json!({"note": {"text": "x", "priority": 256}}),
            "out of range",
        ),
        (json!({}), "missing field `note`"),
    ] {
        let refused = invoke(&host, &notes, "annotate", &request)
            .await
            .expect_err("refused");
        assert!(refused.starts_with("refused:"), "{refused}");
        assert!(refused.contains(reason), "{refused} lacks {reason}");
    }
    assert_eq!(
        invoke(
            &host,
            &notes,
            "relabel",
            &json!({"change": {"id": 1, "add": ["a", "b"]}})
        )
        .await
        .unwrap(),
        json!(2)
    );

    // Refused requests never reached the provider: ids continue.
    let filed = invoke(
        &host,
        &notes,
        "annotate",
        &json!({"note": {"text": "last"}}),
    )
    .await
    .unwrap();
    assert_eq!(filed["detail"]["id"], json!(3));

    // Other interfaces of the same manifest, including one without
    // parameters (`null`).
    let commands = manifest_service(&manifest, "counter-commands/v1").expect("commands");
    assert_eq!(
        invoke(&host, &commands, "incr", &json!({"by": 5}))
            .await
            .unwrap(),
        json!(5)
    );
    let state = manifest_service(&manifest, "counter-state/v1").expect("state");
    assert_eq!(
        invoke(&host, &state, "get", &Value::Null).await.unwrap(),
        json!(5)
    );
    assert!(
        invoke(&host, &state, "get", &json!({}))
            .await
            .unwrap_err()
            .starts_with("refused:")
    );
    // Events-only interfaces have no operations to call.
    assert!(manifest_service(&manifest, "counter-events").is_err());
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_calls_hold_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
