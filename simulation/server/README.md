# server: the server and client simulation

Deterministic simulation testing for `bmux_server`, `bmux_client`, `bmux_ipc`
and the plugins that give the server its panes. Run it with `cargo sim server`; see
[the simulation README](../README.md).

Each run has one machine: a real server on an executor of its own, as a server
process has, reached by one to four real clients over simulated local sockets
(a Unix socket on Linux or macOS, a named pipe on Windows, drawn from the
seed). Clients append entries to a journal the server keeps on the simulated
disk, leave and come back, while the server is killed and started again under
them, sometimes by a power cut; at the end it is asked to stop. Socket buffers
hold from 16 bytes up, reads and writes may be short, and accepting may fail as
in a process out of file descriptors.

The journal is a service handler standing in for a plugin; everything between
the two ends of a call is bmux's own.

In half the runs the server also loads the real sessions, contexts, clients,
permissions, snapshot, workspaces, tabs, pane runtime, recording and playbook plugins, bundled into the
program, and two clients type lines into one shared pane and read its screen, reconnecting when the server dies. A third
makes, names and moves tabs, whose status the tabs plugin asks simulated `git`
(which sometimes never answers) and `hostname` programs for. A fourth starts
recordings of everything, writes events of its own into them, and stops them or
leaves them open for up to ten seconds; no run exports one. A fifth has the
server run playbooks, steps through, resumes and stops them. The `bmux` that plays
one is a simulated program that uses the engine's real control channel and whose
actions only take time; sometimes it is too old, hangs, or dies midway. The
pane's shell is a small simulated program on `switchy_pty`'s simulated terminal.
`SERVER_SIM_PANES=1` (or `0`) makes every run do so (or none). The plugins are
loaded by the plugin test host rather than by the CLI's own loader. Such a server
is sometimes asked to stop instead of killed, and clients sometimes ask it to save;
each new server is asked for the sessions and tabs the ones before it saved.
Before a third of the crashes the server is left up for as long as the snapshot
plugin may take to save a change by itself, and then what the clients saw before
must outlast the crash though nobody asked for a save. Half
the time a server is left up until a tab change is answered, so that there is
something to lose.

With `SIMULATOR_PTY_FAULTS`, terminals have faults: the system sometimes refuses
to start a process, and reads and writes are interrupted or cut short. A new
session or tab, or a playbook, whose program is refused is no finding when the
answer says so and nothing of it is left: the client asks again. A restored pane
whose shell is refused stays, and says why when typed into; the client restarts
it. With these faults, input whose delivery is unconfirmed is typed again, for two
simulated minutes at most. Any other answer is a finding, with faults too.

`SERVER_SIM_LOG=debug` (or `bmux_server=debug`) prints bmux's own logs.

`tests/processes.rs` starts simulated processes through the plugin SDK's process
API, as a plugin does. `tests/storage.rs` cuts the power after a plugin was told its
value is stored, and reads it back: here no snapshot puts back what storage lost.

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
9. A pane opens on a running server, and what any client types into it is
   answered on its screen.
10. Every server after a session was saved, or after a server that had it was
    asked to stop or was up for the time a change is saved in, has that session
    and its pane, whatever happened since.
11. A client's tabs are listed with the names and in the order it was last
    answered. After a restart those saved are, as they were then or as any change
    asked for since made them. One that was closed just before may return, last.
12. Every server lists the recordings started before it, each ended. One that was
    stopped, by a client or with its server, holds every event answered, in order;
    one that was cut short holds those answered two seconds before, and none
    without the ones before it.
13. A playbook the server runs plays as many actions as it was allowed, and settles
    when it is stopped, whatever its program does; what it ran in is gone then. No
    program outlives its server.

Its first runs found two bugs: one failed accept ended the server with every
session in it, and a client that kept reading was disconnected when one large
answer took more than five seconds. Invariant 10 found that a power cut could take
the saved sessions away with the directory they were saved in, which nobody had made
durable. Invariant 12 found two more a power cut showed: a recording recovered after
a kill was marked complete before its events were on the disk, and one with a
hole within an event could not be read past it. Invariant 13 found that the program
playing a playbook went on without its server after a crash. `tests/playbooks.rs`
looks at one attempt over many schedules, and found that one which had cleaned up could
be told to have failed, and that a report nobody could read kept a program from
being stopped. Two bugs planted in it (a short write
that skips bytes, an answer sent before its entry is stored) are each caught
within 20 runs; one planted in the pane runtime (a client that attaches takes
away the first one's right to type) fails 58 of 60 runs with panes; one in the
tabs plugin (a restore that forgets the saved order) fails 1 of 60. In
the recording plugin, recovery that marks nothing as ended fails 15 of 60 runs with
panes, and a writer that never writes what it holds while idle 2 of 100.
