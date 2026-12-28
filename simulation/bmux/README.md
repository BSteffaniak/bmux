# bmux: the simulation of all of bmux

Deterministic simulation testing for all of bmux, as people run it. Run it with
`cargo sim`; see [the simulation README](../README.md).

Each run has one to three machines (all Linux or all macOS, drawn from the seed),
each with its own disk, processes, environment and place on the network. Someone at
each of them, all at once, uses the real `bmux` program
there: every command goes through its real entry point
(`bmux_cli::program::main`), as a simulated process with its own arguments,
standard streams and process-wide state, and `bmux server start --daemon` starts
the server as another. The plugins are loaded by bmux's own loader, bundled into
the program (`Cargo.toml` lists them; the others join as they become
deterministic).

They start a server, create, list and kill sessions (by name or id), and stop the
server or see it killed, up to three times. The program panes run is a small
simulated shell.

They also attach, in a window of their own: a simulated terminal emulator
(`src/window.rs`) that shows what the real `bmux attach` draws and answers what it
asks. They type commands, read the answers from the screen, resize the window, and
detach or close it.

Where there are several machines, one of them then lets someone at another use its
`bmux` (`src/visit.rs`): they pair as people do, looking at both screens, and the
guest uses the host's sessions over the simulated network until the host revokes that.

`SIMULATOR_BMUX_LOGS=1` prints the machine's logs, and the threads left, at the end
of a run.

`SIMULATOR_BMUX_MACHINES=N` gives every run N machines.

Invariants checked:

1. A command does what it was asked, says so, and exits with 0.
2. A server that was started runs until it is asked to stop.
3. A server that was stopped is gone, with everything it ran, and another one can start.
4. The sessions a server lists are those people created and did not kill, also after a restart.
   A crash may undo what changed in its last seconds.
5. What someone types into an attached session reaches its shell, and the screen shows the
   answer; attaching again shows what was there.
6. An attached `bmux` ends when it is detached or its window is closed, and leaves the
   terminal as it found it. The server then counts it as attached no more.
7. Someone paired with a host reaches its sessions from another machine, as if there.
8. A host serves nobody it revoked.
9. Every simulated thread ends with the run.
