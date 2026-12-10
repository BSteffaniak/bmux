# bmux_attach_input_protocol

The typed input contract of attach UI that a plugin publishes from outside
the attach client (a presentation it publishes as retained state).

`bpdl/attach-input-protocol.bpdl` declares one `@provider-scoped` interface,
`attach-input`: every plugin that publishes such a UI provides it under the
capability its own BPDL world names
(`provide attach_input.attach-input capability <id>;`) and serves it with a
generated provider (`provide_scoped::<dyn attach_input::v1::AttachInput>()`).
The attach client invokes `handle-input` at the endpoint the presentation
publishes, through the generated endpoint and request types.

The crate also converts between the wire records and the attach client's
input types (`bmux_plugin::AttachInputEvent`, `AttachInputResult`). The
contract is domain-agnostic: pointer, key and allocation input, nothing about
what is drawn.
