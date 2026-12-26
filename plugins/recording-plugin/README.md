# bmux_recording_plugin

Shipped recording plugin for bmux. Owns `RecordingRuntime` (manual +
rolling) and serves recording control operations via typed dispatch.

The host's producers write into the runtime through the `RecordingSink` the
plugin installs as the host's producer sink, through the recording bridge
the host offers it as a host port (in either packaging mode), so
`packages/server` does not depend on this crate.

## What is on disk

Each recording is a directory: `manifest.json`, event segments
(`events_N.bin`), and a display track per attached client
(`display-<client>.bin`, or `.partN.bin` while a rolling recording writes it).
Beside them lie files the processes involved work together through:

- `owner.lock`: the recording's writer holds it locked until the recording is
  finished. The system lets go of it when the server ends, however it ends. A
  recording that is not finished and whose lock is free is marked
  `interrupted`, with its end read from its segments, when a server starts.
  One written by an older bmux has no lock, and is marked after a day without a
  change.
- `segments.lock`: whoever reads a rolling recording's segments shares it. Old
  segments are only removed by whoever holds it alone.
- `display-<client>.lock` and `display-<client>.clock`: that a client writes its
  track now, and the instant, on the track's clock and on the wall clock, up to
  which the track is on disk.

A recording that ended without its writer finishing it says so in its manifest
(`outcome`: `interrupted` or `failed`, with the reason). It is listed, exported
and pruned like any other, but its retention counts from when it was marked
(`settled_epoch_ms`), not from its last event.

A rolling recording that was stopped or failed is removed when rolling recording
starts again, unless a cut still reads it. The display tracks of clients that are
gone are removed once the rolling window has passed.

An event of more than 4 MiB is replaced by a custom event,
`bmux.recording`/`event-omitted`, that says what was left out. Longer output and
input is recorded in several events.

## Cuts

A cut asks the recording's writer and every attached client for what they have
not written yet, and waits up to 2 seconds for the writer and 1 second for the
clients. It then reads the segments, which stay until it is done: clearing the
rolling recording waits for the cuts accepted before it. The last seconds of a
rolling recording that failed are counted back from the failure. Events and
display frames are placed on the wall clock, so a screen that stood still before
the cut stands still for as long in it.

The outcome of a queued cut is kept for an hour after it finished, and for the
latest 128.
