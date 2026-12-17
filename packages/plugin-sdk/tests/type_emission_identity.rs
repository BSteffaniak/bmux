//! The data-types-only emission (`codegen_rust::emit_types`) carries the full
//! emission's interface identity at the same paths, with the same values and
//! the same types, so code naming `contract::INTERFACE_ID` builds against
//! either. Both are generated from `fixtures/identity.bpdl` by `build.rs`.

// Generated code: a private fixture module leaves its re-exports and helpers unused.
#[allow(
    dead_code,
    unused_imports,
    unused_variables,
    clippy::derive_partial_eq_without_eq,
    clippy::let_unit_value,
    clippy::missing_const_for_fn
)]
mod full {
    include!(concat!(env!("OUT_DIR"), "/identity_full.rs"));
}

#[allow(dead_code, clippy::derive_partial_eq_without_eq)]
mod types {
    include!(concat!(env!("OUT_DIR"), "/identity_types.rs"));
}

use bmux_plugin_sdk::{CapabilityId, InterfaceId, OperationId, PluginEventKind};

#[test]
fn interface_identity_matches_the_full_emission() {
    // Typed bindings: the constants have the SDK's own types.
    let pairs: [(InterfaceId, InterfaceId); 5] = [
        (types::catalog::INTERFACE_ID, full::catalog::INTERFACE_ID),
        (
            types::catalog_events::INTERFACE_ID,
            full::catalog_events::INTERFACE_ID,
        ),
        (types::store_v1::INTERFACE_ID, full::store_v1::INTERFACE_ID),
        (types::store_v2::INTERFACE_ID, full::store_v2::INTERFACE_ID),
        // The v1 alias resolves in both.
        (types::store::INTERFACE_ID, full::store::INTERFACE_ID),
    ];
    for (types, full) in pairs {
        assert_eq!(types, full);
    }
    assert_eq!(types::catalog::INTERFACE_ID.as_str(), "catalog");
    assert_eq!(types::store_v2::INTERFACE_ID.as_str(), "store/v2");

    let operations: [(OperationId, OperationId); 3] = [
        (
            types::catalog::OP_LIST_ENTRIES,
            full::catalog::OP_LIST_ENTRIES,
        ),
        (
            types::catalog_commands::OP_PUT_ENTRY,
            full::catalog_commands::OP_PUT_ENTRY,
        ),
        (types::store_v2::OP_GET, full::store_v2::OP_GET),
    ];
    for (types, full) in operations {
        assert_eq!(types, full);
    }

    let capabilities: [(CapabilityId, CapabilityId); 2] = [
        (types::capabilities::READ, full::capabilities::READ),
        (types::capabilities::WRITE, full::capabilities::WRITE),
    ];
    for (types, full) in capabilities {
        assert_eq!(types, full);
    }

    let kinds: [(PluginEventKind, PluginEventKind); 2] = [
        (
            types::catalog_events::EVENT_KIND,
            full::catalog_events::EVENT_KIND,
        ),
        (
            types::catalog_focus::STATE_KIND,
            full::catalog_focus::STATE_KIND,
        ),
    ];
    for (types, full) in kinds {
        assert_eq!(types, full);
    }
    assert_eq!(
        types::catalog_events::EVENT_KIND.as_str(),
        "acme.identity/catalog-events"
    );

    assert_eq!(
        types::catalog::SERVICE_CONTRACT,
        full::catalog::SERVICE_CONTRACT
    );
    assert_eq!(
        types::store_v2::SERVICE_CONTRACT,
        full::store_v2::SERVICE_CONTRACT
    );
    assert!(!types::catalog::SERVICE_CONTRACT.is_empty());
}

#[test]
fn event_payload_aliases_name_the_same_types() {
    let entry = types::catalog::Entry {
        name: "a".into(),
        total: bmux_plugin_sdk::U128::new(7),
        extra: None,
    };
    let payload: types::catalog_events::EventPayload = entry.clone();
    let json = serde_json::to_value(&payload).expect("serialize");
    let full: full::catalog_events::EventPayload =
        serde_json::from_value(json).expect("deserialize");
    assert_eq!(full.name, entry.name);
    let _: types::catalog_focus::StatePayload = String::new();
}
