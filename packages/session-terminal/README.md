# bmux_session_terminal

The session terminal host port. A CLI invocation offers its terminal
(`TerminalClient`) to the sessions plugin's activations as the host port
`bmux.sessions.terminal`, in either packaging mode: in process the plugin runs
a terminal command (attach, detach, kill-session, kill-all-sessions) on the
client itself; inside a dynamic library it asks the CLI to run the command
there and gets its exit code back.

The CLI composes this crate whether or not it bundles the sessions plugin, so
a dynamic sessions plugin's terminal commands work with any CLI build.
