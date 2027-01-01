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

They start a server, create, list and kill tabs (by name or id), and stop the
server or see it killed, up to three times. The program panes run is a small
simulated shell.

They also attach, in a window of their own: a simulated terminal emulator
(`src/window.rs`) that shows what the real `bmux attach` draws and answers what it
asks. They type commands, read the answers from the screen, resize the window, and
detach or close it. They copy an answer now and then (`src/clipboard.rs`): two in three
machines have a desktop, with a clipboard its programs share; at the others `bmux` copies
through the terminal. With several tabs they click from one to another on the tab bar
(`src/tabs.rs`), and in the Appearance panel they try themes, two of them drawn by Lua
scripts, and keep one or none (`src/themes.rs`). Some look for the effects bterm's windows draw (`bmux shaders`), which
their terminal cannot (`src/effects.rs`). Or they search for a tab in the
finder, which they open by its key or from the command palette, or name it in the form
of an action they configured (`src/finder.rs`). They open and close the sidebar, and click
tabs there too (`src/sidebar.rs`).

Some publish files of their own as a signed plugin repository, in a folder, and install,
update and remove what it offers (`src/plugins.rs`).

Where there are several machines, one of them then lets someone at another use its
`bmux` (`src/visit.rs`): they pair as people do, looking at both screens, and the
guest uses the host's tabs over the simulated network until the host revokes that.
Or the guest can log in to the host's machine, and adds it with `bmux machine`: bmux starts
there and pairs the two over `ssh` by itself (`src/ssh.rs` is the simulated `ssh`).
While the guest is attached, things go wrong (`src/trouble.rs`): the machines lose their
way to each other, wholly or in one direction, the guest goes offline, the relays go
down, or the host's `bmux` is stopped or killed or its machine loses power, and comes
back. The guest does nothing about it but type on.

Half the time all of them then make their machines a cluster (`src/gathering.rs`), as
people do: one runs `bmux cluster create`, each other one `bmux cluster join` with the
invite a member shows. They create workspaces whose shells run on any of the machines,
attach to them at any member, through trouble too, and leave the cluster.

`SIMULATOR_BMUX_LOGS=1` prints the machine's logs, and the threads left, at the end
of a run.

On macOS `cargo sim` makes at most six runs at once, as more pass the threads the system
allows a process; `SIMULATOR_MAX_PARALLEL` changes that.

`SIMULATOR_BMUX_MACHINES=N` gives every run N machines.

Invariants checked:

1. A command does what it was asked, says so, and exits with 0.
2. A server that was started runs until it is asked to stop.
3. A server that was stopped is gone, with everything it ran, and another one can start.
4. The tabs a server lists are those people created and did not kill, also after a restart.
   A crash may undo what changed in its last seconds.
5. What someone types into an attached tab reaches its shell, and the screen shows the
   answer; attaching again shows what was there. Nothing is left of what was drawn before.
6. An attached `bmux` ends when it is detached or its window is closed, and leaves the
   terminal as it found it. The server then counts it as attached no more.
7. Someone paired with a host reaches its tabs from another machine, as if there.
8. A host serves nobody it revoked, and a cluster no machine that left it.
9. Someone attached from another machine goes on after broken links, failed relays, and a
   server or machine that went down and came back, without doing anything about it. What they
   type reaches the shell at most once, in order, and all of it does if the network fails for
   a few seconds only.
10. Machines that joined are one cluster: each lists the same members and workspaces, and what
    someone types into a workspace at any of them reaches its shell, on whichever it runs.
11. Every simulated thread ends with the run.
12. What someone copies from a tab is on the clipboard of the machine they sit at, or given
    to their terminal if that machine has none.
13. The tab bar of an attached `bmux` names the tab it shows, and clicking another one there
    shows that one, as it was left.
14. The theme someone keeps is that of the window, and of every one opened later, also after the
    server was started again. One they only tried is gone once they leave the panel, also if
    their window closes meanwhile. The one that
    tells how busy a pane is does so, of the processes that run in it.
15. Someone who searches for a tab in the finder, opened by its key or from the command
    palette, or names it in the form of an action configured for that, comes to the one they
    pick, as it was left. Leaving either changes nothing. Some type all of it, and their next
    line, without a look at the screen: each part goes where it would have gone had they waited.
16. The sidebar someone opens is there in every later window at that machine too, until they
    close it, also after the server was started again. It lists the tabs, and clicking one
    there shows that one, as it was left.
    (Not checked, as it does not hold: a tab killed just before a crash may run again after it,
    and is then on no tab bar and in no sidebar.)
17. Someone who closes the tab they are in comes to another one, as it was left, and the closed
    one is gone. Who thinks better of it stays where they were.
18. The plugins someone installed from a repository are those `bmux` lists, in the version
    they last chose, also after the server was started again or its machine lost power.
