# bmux_context_state

Neutral primitive crate hosting the reader/writer traits and persisted
snapshot form for the contexts-plugin domain.

The concrete `ContextState` struct lives in the plugin impl crate
(`bmux_contexts_plugin`); this crate hosts only the trait abstractions.
