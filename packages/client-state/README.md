# bmux_client_state

Neutral primitive crate hosting the reader/writer traits and persisted
snapshot form for the clients-plugin domain.

The concrete `FollowState` struct lives in the plugin impl crate
(`bmux_clients_plugin`); this crate hosts only the trait abstractions.
