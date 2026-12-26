# bmux_cluster_plugin_client

Client-side native attach adapter for the cluster plugin. This crate owns
`cluster://` target semantics, federated attach composition, worker stream
routing, and cluster-specific attach actions while using the generic
`bmux_client` attach-provider contract.

## Machines that are down

Each machine whose panes are in view is asked by itself and followed over its
own connection. One that is silent for 5 seconds, or cannot be reached, is
unreachable: its panes show a notice with its name in place of their screens,
refuse input (never kept for later), and come back by themselves. Unreachable
is what this viewer sees. It is no word about the programs, which may still run
(see ADR-0004).
