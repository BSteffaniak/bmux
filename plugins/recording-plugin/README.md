# bmux_recording_plugin

Shipped recording plugin for bmux. Owns `RecordingRuntime` (manual +
rolling) and serves recording control operations via typed dispatch.

The host's producers write into the runtime through the `RecordingSink` the
plugin installs as the host's producer sink, through the recording bridge
the host offers it as a host port (in either packaging mode), so
`packages/server` does not depend on this crate.
