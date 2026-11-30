# BMUX replay marker

The private OSC that `bmux-bench replay` puts in each frame it plays, naming the
frame and when it was written. A terminal ignores it; the pane runtime and an
attach client run with `BMUX_REPLAY_LOG` find it again to log end-to-end
latency. This crate is the one definition shared by the benchmark and the
runtime, so the runtime does not link the benchmark library.
