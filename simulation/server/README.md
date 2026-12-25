# server: the server and client simulation

Deterministic simulation testing for `bmux_server`, `bmux_client` and
`bmux_ipc`. Run it with `cargo sim server`; see
[the simulation README](../README.md).

Each run has one machine: a real server on an executor of its own, as a server
process has, reached by one to four real clients over simulated local sockets
(a Unix socket on Linux or macOS, a named pipe on Windows, drawn from the
seed). Clients append entries to a journal the server keeps on the simulated
disk, leave and come back, while the server is killed and started again under
them, sometimes by a power cut; at the end it is asked to stop. Socket buffers hold from 16 bytes up,
reads and writes may be short, and accepting may fail as in a process out of
file descriptors.

The journal is a service handler standing in for a plugin; everything between
the two ends of a call is bmux's own. Plugins are not loaded yet.

Invariants checked:

1. A running server accepts and greets every client that reaches it.
2. An answer is the answer to the request it was sent for.
3. An answered entry is in the journal exactly once, whatever crashed since;
   one that was never answered is there at most once.
4. One client's entries are in the journal in the order it sent them.
5. Nothing but a crash or a request to stop ends a server.
6. A server asked to stop does, without error, and its clients see it go.
7. Every simulated thread ends with the run.
8. The machine's programs have one identity, whichever starts first and whatever
   cut the power since.

Its first runs found two bugs: one failed accept ended the server with every
session in it, and a client that kept reading was disconnected when one large
answer took more than five seconds. Two bugs planted in it (a short write
that skips bytes, an answer sent before its entry is stored) are each caught
within 20 runs.
