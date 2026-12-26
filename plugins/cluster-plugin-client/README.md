# bmux_cluster_plugin_client

Client-side native attach adapter for the cluster plugin. This crate owns
`cluster://` target semantics, federated attach composition, worker stream
routing, and cluster-specific attach actions while using the generic
`bmux_client` attach-provider contract.

The server the attach was opened on (the local one, or the host chosen with
`--target`) is the cluster ingress; the name in `cluster://` is never dialled.
When the connection to it is lost, the CLI opens the provider again on that same
server. The view resumes when nothing was committed meanwhile, and otherwise
starts from a fresh snapshot, on the tab it showed. It stays with the workspace it
was opened on, also when that has another name by then. An ingress that left the
cluster, a workspace that is gone or empty, and a refusal by the server end the
attach with the reason. Input is not sent again on a new connection.

## Machines that are down

Each machine whose panes are in view is asked by itself and followed over its
own connection. One that is silent for 5 seconds, or cannot be reached, is
unreachable: its panes show a notice with its name in place of their screens,
refuse input (never kept for later), and come back by themselves. Unreachable
is what this viewer sees. It is no word about the programs, which may still run
(see ADR-0004).
