# BMUX error

The error report bmux code propagates to a top-level reporter (the CLI, a plugin
command, a log line). It carries a source error or a message, the context each
caller adds on the way up, and a backtrace when `RUST_BACKTRACE` or
`RUST_LIB_BACKTRACE` asks for one.

Libraries whose callers branch on the failure return their own typed errors;
those convert into this report with `?`.

- `{}` shows the outermost context, `{:#}` the whole chain joined by `": "`.
- `{:?}` shows the outermost context followed by a `Caused by:` list (and the
  backtrace when captured); `{:#?}` shows the structure.
- `downcast_ref`, `downcast_mut` and `downcast` find any context value or the
  source error; `chain` walks every cause, including a source error's own.
