//! The counter-notes contract's wire attributes, bundled and as a real
//! dylib, under `TestHost`: a `@strict` note refuses fields it does not
//! declare and requires its undefaulted fields, absent `@default` fields
//! decode to their defaults, `json` metadata and tagged variants cross
//! intact, and the operation's parameter envelope stays lenient.
//!
//! Raw calls go through the host's checked-frame route (as a dylib consumer
//! would) with hand-written request shapes, which is how a writer that does
//! not share these generated types reaches the provider.

use std::marker::PhantomData;

use bmux_example_counter_plugin_api::counter_notes;
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{TypedServiceEndpoint, invoke_typed_service};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use counter_notes::v1::{Anchor, Client, Filed, Note};
use serde::Serialize;

type Annotate = counter_notes::client::AnnotateEndpoint;
type Relabel = counter_notes::client::RelabelEndpoint;

/// The generated `annotate` route, with a request shape of the test's choosing.
struct Raw<T>(PhantomData<T>);

impl<T: Serialize + Sync> TypedServiceEndpoint for Raw<T> {
    type Request = T;
    type Response = Filed;
    const CAPABILITY: bmux_plugin_sdk::CapabilityId =
        <Annotate as TypedServiceEndpoint>::CAPABILITY;
    const KIND: bmux_ipc::InvokeServiceKind = <Annotate as TypedServiceEndpoint>::KIND;
    const INTERFACE_ID: bmux_plugin_sdk::InterfaceId =
        <Annotate as TypedServiceEndpoint>::INTERFACE_ID;
    const SERVICE_CONTRACT: &'static [u8] = <Annotate as TypedServiceEndpoint>::SERVICE_CONTRACT;
    const OPERATION: bmux_plugin_sdk::OperationId = <Annotate as TypedServiceEndpoint>::OPERATION;
}

/// `relabel`'s parameters as a writer that names its fields differently
/// would send them.
#[derive(Serialize)]
struct RenamedChange {
    smuggled: u64,
    unknown: Vec<String>,
}

/// Send `payload` (already encoded, in whatever representation) to
/// `relabel` through the host's checked-frame route.
async fn relabel_raw(host: &TestHost, payload: &[u8]) -> Result<u64, String> {
    use bmux_plugin_sdk::TypedDispatchClient as _;
    let checked = bmux_plugin_sdk::service_contract::encode(
        <Relabel as TypedServiceEndpoint>::INTERFACE_ID.as_str(),
        <Relabel as TypedServiceEndpoint>::SERVICE_CONTRACT,
        payload,
    )
    .unwrap();
    let response = host
        .services()
        .invoke_service_raw(
            <Relabel as TypedServiceEndpoint>::CAPABILITY.as_str(),
            <Relabel as TypedServiceEndpoint>::KIND,
            <Relabel as TypedServiceEndpoint>::INTERFACE_ID.as_str(),
            <Relabel as TypedServiceEndpoint>::OPERATION.as_str(),
            checked,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    let accepted = bmux_plugin_sdk::service_contract::decode_response(&response)
        .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::decode_service_message(accepted).map_err(|error| error.to_string())
}

#[derive(Serialize)]
struct Params<N> {
    note: N,
}

#[derive(Serialize)]
struct Bare {
    text: &'static str,
}

/// `anchor` spelled as its internally tagged wire form, without `step`.
#[derive(Serialize)]
struct SpanWithout {
    kind: &'static str,
    from: u64,
    to: u64,
}

#[derive(Serialize)]
struct Anchored<A> {
    text: &'static str,
    anchor: A,
}

#[derive(Serialize)]
struct Smuggled {
    text: &'static str,
    smuggled: bool,
}

#[derive(Serialize)]
struct Untitled {
    priority: u8,
}

#[derive(Serialize)]
struct SpanSmuggled {
    kind: &'static str,
    from: u64,
    to: u64,
    smuggled: u64,
}

/// The envelope (operation parameters) with a field this provider does not
/// know: a newer caller's addition.
#[derive(Serialize)]
struct NewerParams {
    note: Bare,
    hint: Vec<String>,
}

async fn raw<T: Serialize + Sync>(host: &TestHost, request: &T) -> Result<Filed, String> {
    let mut services = host.services();
    invoke_typed_service::<_, Raw<T>>(&mut services, request)
        .await
        .map_err(|error| format!("{error:?}"))
}

fn stored(filed: Filed) -> (u64, Note) {
    match filed {
        Filed::Stored { value, note, .. } => (value, *note),
        Filed::Rejected { reason } => panic!("rejected: {reason}"),
    }
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?;

    // Generated types round-trip in full: json metadata, the internally
    // tagged anchor and the adjacently tagged outcome.
    let note = Note {
        text: "peak".into(),
        anchor: Anchor::Span {
            from: 2,
            to: 8,
            step: 3,
        },
        meta: serde_json::json!({"tool": "probe", "args": [1, 2.5, true, null, {"deep": "x"}]}),
        labels: vec!["a".into(), "b".into()],
        priority: 7,
        author: Some("tester".into()),
    };
    for client in [host.client::<Client>(), host.remote::<Client>()] {
        assert_eq!(
            stored(client.annotate(note.clone()).await?),
            (2, note.clone())
        );
        assert!(matches!(
            client
                .annotate(Note {
                    text: " ".into(),
                    ..note.clone()
                })
                .await?,
            Filed::Rejected { .. }
        ));
    }

    // Absent defaulted fields decode to their defaults.
    let (value, bare) = stored(
        raw(
            &host,
            &Params {
                note: Bare { text: "bare" },
            },
        )
        .await
        .unwrap(),
    );
    assert_eq!(value, 0, "the default anchor is the current value");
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
    let (value, spanned) = stored(
        raw(
            &host,
            &Params {
                note: Anchored {
                    text: "span",
                    anchor: SpanWithout {
                        kind: "span",
                        from: 4,
                        to: 9,
                    },
                },
            },
        )
        .await
        .unwrap(),
    );
    assert_eq!(value, 4);
    assert_eq!(
        spanned.anchor,
        Anchor::Span {
            from: 4,
            to: 9,
            step: 1
        }
    );

    // The parameter envelope is lenient: a field it does not declare is
    // stepped over.
    let newer = NewerParams {
        note: Bare { text: "newer" },
        hint: vec!["ignored".into()],
    };
    assert_eq!(stored(raw(&host, &newer).await.unwrap()).1.text, "newer");

    // The strict note is not: an unknown field fails the call before the
    // provider runs, as does a missing field without a default, and the
    // strict anchor refuses its own unknown fields.
    let refused = raw(
        &host,
        &Params {
            note: Smuggled {
                text: "x",
                smuggled: true,
            },
        },
    )
    .await
    .expect_err("an unknown note field is refused");
    assert!(refused.contains("unknown field `smuggled`"), "{refused}");
    let refused = raw(
        &host,
        &Params {
            note: Untitled { priority: 1 },
        },
    )
    .await
    .expect_err("a missing required field is refused");
    assert!(refused.contains("missing field `text`"), "{refused}");
    let refused = raw(
        &host,
        &Params {
            note: Anchored {
                text: "x",
                anchor: SpanSmuggled {
                    kind: "span",
                    from: 1,
                    to: 2,
                    smuggled: 3,
                },
            },
        },
    )
    .await
    .expect_err("an unknown anchor field is refused");
    assert!(refused.contains("unknown field `smuggled`"), "{refused}");

    // Typed-stable is the only representation a provider reads. A
    // positional frame whose fields have names the strict record does not
    // declare is a valid positional encoding of the request, so a decoder
    // that fell back to positional bytes would accept it; it is refused.
    let typed = bmux_plugin_sdk::encode_service_message(&counter_notes::client::RelabelRequest {
        change: counter_notes::v1::LabelChange {
            id: 1,
            add: vec!["x".into(), "y".into()],
        },
    })
    .unwrap();
    assert_eq!(relabel_raw(&host, &typed).await, Ok(2));
    let positional = bmux_plugin_sdk::codec::to_positional_vec(&Params {
        note: RenamedChange {
            smuggled: 1,
            unknown: vec!["x".into()],
        },
    })
    .unwrap();
    assert!(
        bmux_plugin_sdk::codec::from_positional_bytes::<counter_notes::client::RelabelRequest>(
            &positional
        )
        .is_ok(),
        "the positional frame decodes positionally"
    );
    let refused = relabel_raw(&host, &positional)
        .await
        .expect_err("a positional frame is refused");
    assert!(refused.contains("typed-stable decode failed"), "{refused}");
    assert!(!refused.contains("positional"), "{refused}");

    // Refused notes were never filed: ids continue from the accepted ones.
    let Filed::Stored { id, .. } = host.remote::<Client>().annotate(note).await? else {
        panic!("the provider keeps serving");
    };
    assert_eq!(id, 6);
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn note_wire_attributes_hold_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
