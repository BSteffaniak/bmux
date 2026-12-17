# bmux_plugin_ident

The string-backed identifier newtypes of bmux plugin contracts:
`InterfaceId`, `OperationId`, `CapabilityId` and `PluginEventKind`.

BPDL-generated code names its interface identity with these types. They
depend only on `serde`, so a crate built where the plugin SDK does not build
(a browser frontend on `wasm32-unknown-unknown`) can hold the same constants;
`bmux_plugin_sdk` re-exports them.
