# Bterm native rendering performance

## Measurement harness

These tools measure the whole keystroke-to-display path, idle cost, renderer CPU
and
server memory. Each runs on an isolated runtime it owns (never an existing bmux
server) and
reports numbers to compare across revisions on the same machine. Recorded
baselines live in
[`docs/perf-baselines/`](perf-baselines/README.md); the first is at the end of this section.

### Keystroke latency traces

`BMUX_LATENCY_TRACE=1` turns on latency marks (`bmux_perf_telemetry::trace`,
phase channel
`[bmux-latency-phase-json]`). Every mark carries `t_ns` from a clock all
processes of the
machine share (each process anchors its monotonic clock to the system clock
once), so marks
from the window, the attach client and the server order against each other. Use
`BMUX_PHASE_TIMING_MODE=buffered` to keep them out of the hot path until exit.

| Mark (`latency.*`)        | Where                                                               |
| ------------------------- | ------------------------------------------------------------------- |
| `key.sent`                | (`perf-bterm-keys.py`) a key is about to be given to the X server   |
| `key.input`               | bterm platform: a key arrived (starts the trace: `seq`, `t0_ns`)    |
| `key.attach_dequeue`      | the attach loop took the traced key off its input queue             |
| `key.socket_write`        | its input bytes were written to the server socket (`pane_id`)       |
| `server.request_received` | the server parsed the request (`request_id`, `operation`)           |
| `server.request_started`  | the request left its connection lane and started running            |
| `pane.input_resolved`     | the pane runtime resolved the target pane (after the manager lock)  |
| `pane.pty_written`        | the input's `write(2)` to the PTY returned                          |
| `pane.pty_read`           | the pane's reader thread read output from the PTY                   |
| `pane.frame_built`        | a pane frame was encoded for a client                               |
| `server.frame_written`    | the server wrote a frame to a client socket (`lane`)                |
| `attach.frame_received`   | the attach client received a pushed pane frame                      |
| `attach.frame_applied`    | it applied the frame to its pane replica                            |
| `attach.published`        | it handed a composed retained frame to the host (`revision`)        |
| `key.accepted`            | (echo benchmark) the accepted frame showed the key's echo           |
| `bterm.output_received`   | bterm's main thread took the frame                                  |
| `bterm.surface_acquired`  | `get_current_texture` returned                                      |
| `bterm.presented`         | the frame was presented (`queue.present` and the renderer returned) |

The key's `seq` travels with it inside each process (the native input queue
carries it);
the server-side marks name the pane, not the key, because the input request's
wire format
is a stable service contract that existing servers check. `bmux-perf-tools
report-key-latency --input FILE...` joins the marks per key by `seq`, then pane
and order,
and prints `key_to_<stage>` percentiles; keys must arrive one at a time (each
after its
echo), as the benchmarks send them. To trace a real window, start bterm with
`BMUX_LATENCY_TRACE=1
BMUX_PHASE_TIMING_MODE=buffered` (a managed companion it launches keeps those
two
switches; its stderr is the runtime directory's `companion-startup.log`), type
slowly, exit
(buffered marks are written at exit), and pass bterm's stderr and that log.
`scripts/perf-bterm-keys.py` does this on X11 (Xvfb) with typed keys.

`key.input` is stamped by the window's thread once it is free to take the key, so a trace from
there leaves out the wait behind a slow frame. The script marks when it sent each key
(`key.sent`); given those marks, `report-key-latency` counts every `key_to_<stage>` from the
sending and adds `key_to_input`, the wait itself. Its figures from before 2026-12-26 count from
`key.input`. `--load flood`, `repaint` or `picture` has a second pane print lines, rewrite all
its cells, or show a new 4096x4096 PNG every second while the keys are typed. `--size` sets the
window's size. On lavapipe the wait is mostly the software rasterizer's use of the CPU; with
`--vulkan-driver` and `--running-display` a GPU draws, on a private X server it can show on.

### Echo benchmark and `perf/bterm-key-latency.toml`

`packages/cli/tests/native_echo_integration.rs` drives a real daemon through the
native
attach path with no window. `native_key_latency_benchmark` (ignored; build with
`--release`) sends one native key per sample into a raw-mode echo program (no
line
discipline, no Enter, no process per key) and times admission to the accepted
retained
frame showing the echo. Scenarios: `plain`; `flood` (a second visible pane
writes output
as fast as it can); `slow-command` (a second client keeps asking for full grid
snapshots of
the echo pane). The runner builds the release test, runs every scenario traced
and
reports per stage:

```sh
nix develop --command cargo run --release -p bmux_perf_tools -- \
  run-benchmark --manifest perf/bterm-key-latency.toml --profile normal
```

The SLOs (release: key to PTY write p99 < 1 ms, key to accepted frame p99 < 3
ms) are
report-only in the `normal` profile, as a loaded machine misses them (a quiet one meets
them since 2026-12-28); `--profile enforce` fails on them, `--profile diagnostic` adds every stage.

### Idle counters

With `BTERM_RENDER_TELEMETRY=1`, bterm prints a `bterm_idle` line at the first
event after
each second: event-loop iterations, window events, wakes, redraws, dispatched
events, new
presentations and retained replays per second. `BMUX_ATTACH_PHASE_TIMING` adds
`attach.loop_rate` (attach-loop iterations per second) and
`BMUX_PLUGIN_PHASE_TIMING` adds
`bmux.decoration.tick_rate` (decoration animation ticks per second, and how many
changed
anything) on the same rule. An idle window should report close to zero of each.

`scripts/perf-bterm-idle.py` measures a whole idle window from outside: it
launches bterm
on a private managed root, waits, and samples CPU time, wakeups (voluntary
context switches
summed over threads) and threads of bterm and its companion server for a fixed
time;
`--theme performance,pulse-border` measures animated borders, and `--sleep-panes
10` a window beside ten panes that each run a job (`sleep`): that is when the
server watches panes' processes, so it shows what reading `/proc` costs
(`read_calls_per_s`), which a window with one idle shell never does.

Both window scripts measure the bundle built last by `cargo xtask bterm build
--profile release` unless `--bterm` names another; without the profile that
command builds a debug bundle.

```sh
cargo xtask bterm build --profile release
scripts/headless-window.sh run -- scripts/perf-bterm-idle.py --output idle.json
scripts/headless-window.sh run -- scripts/perf-bterm-idle.py --sleep-panes 10
```

Decoration animation ticks pause for a client nobody watches (its window covered, minimized
or suspended, or its terminal unfocused), and a `pulse` a decoration script gives a paint
command is drawn by the attach client on its own clock, in at most 30 steps a second, without a
new scene from the server. Measure animated borders with the window focused, or there is nothing
to measure.

### Headless windows and renderer CPU

`scripts/headless-window.sh run -- COMMAND` runs a window with no display: a
private
headless Weston compositor and Mesa's software Vulkan (lavapipe), for bterm or
the renderer
examples. Timings there are CPU timings of software rendering: compare them only
with each
other.

`packages/bterm-native-renderer/examples/headless_render_bench.rs` times the
renderer
without a window (an offscreen renderer on any adapter, lavapipe included) at
80x24,
240x80 and 400x120 for full repaints, scrolling (`move_cells`, reported as
`moves()`), a
glyph working set larger than the text raster cache at 80x24, and an unchanged
repeat. It
reports renderer CPU per frame (renderer telemetry `total_ns` minus GPU wait and
validation), wall time and the render thread's heap allocations:

```sh
nix develop --command cargo run --release -p bterm_native_renderer \
  --example headless_render_bench -- --frames 120
```

The renderer's pixel tests (`src/native_render_tests.rs`) now fail when no
adapter is
found, rather than passing without running: install software Vulkan (lavapipe)
where there
is no GPU, or leave them out with
`cargo nextest run --profile no-gpu`, which counts them as skipped.

### Server memory per pane

`scripts/perf-pane-memory.py --bmux PATH` starts a private server, grows it to
1, 10, 50
and 100 panes, then opens and closes 50 sessions of 4 panes that draw inside DEC
2026
synchronized updates and show a kitty image, sampling the server's RSS, PSS,
swap,
anonymous memory, threads and glibc malloc arenas (64 MiB-aligned heap
reservations) after
each step. `--malloc-stats` keeps mimalloc's statistics when the server uses
mimalloc.

### W0 baseline (2026-12-21)

Recorded at `0a4cb851b` (the instrumentation above added nothing to these runs:
tracing
off) on an AMD Ryzen 9 7945HX (32 threads), NixOS, release builds, with the
machine shared
by other builds (load average 25 to 35 on 32 threads, so tails are noisy). Raw
results:
[`perf-baselines/bterm/w0-baseline-2026-12-21.json`](perf-baselines/bterm/w0-baseline-2026-12-21.json).

Echo (`native_key_input_admission_to_retained_output_acceptance_benchmark`: a
character
and Enter into a `sh` `read` loop, admission to accepted retained frame, 96
samples, three
runs):

| Run | p50     | p95     | p99      |
| --- | ------- | ------- | -------- |
| 1   | 2.05 ms | 6.50 ms | 12.33 ms |
| 2   | 1.60 ms | 2.20 ms | 3.76 ms  |
| 3   | 1.59 ms | 2.15 ms | 3.21 ms  |

Raw echo (`native_key_latency_benchmark` through `perf/bterm-key-latency.toml`:
one native
key per sample into a raw-mode echo program, traced; the harness's own commit
with the
baseline product code, under a heavier load average of 50 to 65):

| Scenario     | key to PTY write p50 / p95 / p99 | key to accepted frame p50 / p95 / p99 |
| ------------ | -------------------------------- | ------------------------------------- |
| plain        | 0.80 / 1.22 / 2.06 ms            | 1.46 / 2.44 / 2.94 ms                 |
| flood        | 2.26 / 5.84 / 11.19 ms           | 5.18 / 8.84 / 10.64 ms                |
| slow-command | 1.13 / 1.71 / 2.58 ms            | 1.73 / 2.38 / 3.30 ms                 |

Plain, per stage (p50 from key arrival): socket write 0.04 ms, server parse 0.09
ms, lane
admission 0.10 ms, pane resolved (after the manager lock) 0.39 ms, PTY write
returned
0.80 ms, echo read 0.84 ms, frame built 0.92 ms, frame applied by the client
1.04 ms,
accepted 1.46 ms. Half the time to the PTY is spent between lane admission and
the write
returning. The key-to-PTY SLO (p99 under 1 ms) is missed in every scenario; key
to frame
(p99 under 3 ms) holds without contention and is missed with it; a flooding pane
more than
triples the median.

Idle window (`perf-bterm-idle.py`, headless Weston + lavapipe, 20 s after 15 s
settling;
wakeups are voluntary context switches over all threads):

| Theme                    | bterm CPU | bterm wakeups/s | bterm threads | bterm RSS | server CPU | server wakeups/s | server threads |
| ------------------------ | --------- | --------------- | ------------- | --------- | ---------- | ---------------- | -------------- |
| default                  | 0.1 %     | 23.6            | 161           | 378 MiB   | 10.5 %     | 126              | 62             |
| performance+pulse-border | 72 %      | 14,844          | 161           | 379 MiB   | 12.8 %     | 245              | 62             |

With the animated border every frame is rendered in software on lavapipe's
threads, so the
bterm row there is mostly lavapipe; the server's idle CPU and wakeups are its
own.

Renderer CPU (`headless_render_bench`, offscreen on lavapipe, 60 frames after 5
warmup;
`cpu` is renderer telemetry `total_ns` minus GPU wait and validation, `text` the
text
rasterization and upload inside it; allocations are the render thread's per
frame):

| Workload     | Size    | Failed | cpu p50   | cpu p99   | text p50  | Allocs/frame | Alloc bytes/frame | Repainted px |
| ------------ | ------- | ------ | --------- | --------- | --------- | ------------ | ----------------- | ------------ |
| full-repaint | 80x24   | 0      | 21.12 ms  | 29.59 ms  | 20.65 ms  | 14866        | 2410273           | 389376       |
| full-repaint | 240x80  | 0      | 134.04 ms | 158.64 ms | 131.02 ms | 84850        | 10740206          | 3893760      |
| full-repaint | 400x120 | 0      | 404.96 ms | 474.48 ms | 397.59 ms | 239625       | 29495681          | 9736935      |
| scroll       | 80x24   | 0      | 16.86 ms  | 20.42 ms  | 16.52 ms  | 12876        | 1896435           | 389376       |
| scroll       | 240x80  | 0      | 138.22 ms | 151.82 ms | 135.34 ms | 88186        | 11231910          | 3893760      |
| scroll       | 400x120 | 0      | 408.52 ms | 455.35 ms | 400.31 ms | 239981       | 29553255          | 9736935      |
| glyph-churn  | 80x24   | 3      | 14.36 ms  | 21.64 ms  | 12.51 ms  | 15699        | 3980437           | 389376       |
| glyph-churn  | 240x80  | 30     | 133.00 ms | 162.87 ms | 126.65 ms | 150989       | 43097349          | 3893760      |
| glyph-churn  | 400x120 | 60     | 0 µs      | 0 µs      | 0 µs      | 0            | 0                 | 0            |
| idle-repeat  | 80x24   | 0      | 58 µs     | 115 µs    | 0 µs      | 56           | 10011             | 0            |
| idle-repeat  | 240x80  | 0      | 380 µs    | 461 µs    | 0 µs      | 56           | 10011             | 0            |
| idle-repeat  | 400x120 | 0      | 969 µs    | 1.58 ms   | 0 µs      | 56           | 10011             | 0            |

Text rasterization is nearly all of it: a full 80x24 repaint of 94 distinct
ASCII glyphs
costs about 21 ms and 15,000 allocations. Scrolling repaints the whole surface
even though
the frame reports its row move. With a working set over the text cache, frames
fail with
`persistent atlas full`: 3 of 60 at 80x24, half at 240x80 and every frame at
400x120. An
unchanged frame costs 58 µs to 1 ms (its damage is empty).

### Before and after the bterm work (2026-12-28)

`970f0207e` against the W0 baseline's product code (`0a4cb851b` with the harness on top),
both built in release and run in turn on the same quiet machine (load average 1 to 4), as
the W0 numbers above were taken under heavy load. Software rendering (lavapipe), so the
window's times are for comparing the two columns only. Medians of three rounds; the animated
border, the sleeping panes and the server's memory were measured once. Raw results:
[`perf-baselines/bterm/final-2026-12-28.json`](perf-baselines/bterm/final-2026-12-28.json).

| Measure                                               | before         | after          |
| ----------------------------------------------------- | -------------- | -------------- |
| Echo: key to accepted frame, p50 / p99                | 0.61 / 0.68 ms | 0.38 / 0.45 ms |
| ... beside a pane that floods output                  | 1.95 / 2.86 ms | 0.56 / 0.72 ms |
| ... while another client asks for full grid snapshots | 0.88 / 1.02 ms | 0.43 / 0.56 ms |
| Echo: key to PTY write beside a flood, p99            | 1.66 ms        | 0.31 ms        |
| Window: key to present, p50 / p95                     | 2.53 / 3.20 ms | 2.13 / 2.89 ms |
| ... beside a pane that floods output                  | 4.06 / 5.39 ms | 2.22 / 3.13 ms |
| Idle: server CPU, wakeups per second                  | 7.4 %, 127     | 0.23 %, 45     |
| Idle: window wakeups per second, RSS                  | 23.6, 380 MiB  | 2.0, 217 MiB   |
| Ten panes running `sleep`: server CPU                 | 15.7 %         | 1.6 %          |
| Animated border: window CPU, server CPU               | 72 %, 9.6 %    | 29 %, 0.5 %    |
| Server RSS, no panes                                  | 115 MiB        | 150 MiB        |
| Server RSS 5 s after closing 50 sessions of 4 panes   | 158 MiB        | 294 MiB        |

The server's memory went up, but does not leak: in a later run its private memory was 285 MiB
after 50 closed sessions, 334 after 150 and 340 after 300, then fell to 181 within a minute
of rest, as threads ended. Beside a new
4096x4096 picture every second (60 keys, one run each) the median fell from 2.65 to 2.17 ms,
but the p99 rose from 3.8 to 12.9 ms, which was a single key.

### Renderer CPU after the glyph, instance and scroll rewrite (2026-12-24)

The same benchmark (60 frames after 5 warmup, lavapipe, the W0 machine under other
builds, load average 12 to 19), the renderer before and after run one after the other:

| Workload | Size | cpu p50 before | cpu p50 after | text p50 before | text p50 after | Text cache hits | Allocs/frame | Repainted px |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| full-repaint | 80x24 | 23.12 ms | 1.37 ms | 22.70 ms | 178 µs | 4.95 % to 100.00 % | 14866 to 160 | 389376 to 389376 |
| full-repaint | 240x80 | 168.18 ms | 15.97 ms | 164.82 ms | 1.93 ms | 29.06 % to 100.00 % | 84850 to 388 | 3893760 to 3893760 |
| full-repaint | 400x120 | 495.72 ms | 9.87 ms | 487.28 ms | 4.74 ms | 5.98 % to 100.00 % | 239625 to 548 | 9736935 to 9736935 |
| scroll | 80x24 | 20.17 ms | 578 µs | 19.72 ms | 18 µs | 26.55 % to 100.00 % | 12876 to 114 | 389376 to 67584 |
| scroll | 240x80 | 166.50 ms | 1.12 ms | 163.23 ms | 28 µs | 24.50 % to 100.00 % | 88186 to 197 | 3893760 to 506880 |
| scroll | 400x120 | 470.95 ms | 2.30 ms | 462.93 ms | 48 µs | 5.91 % to 100.00 % | 239981 to 252 | 9736935 to 1267530 |
| glyph-churn | 80x24 | 15.56 ms | 6.68 ms | 14.09 ms | 5.97 ms | 6.81 % to 21.13 % | 15680 to 9298 | 389376 to 389376 |
| glyph-churn | 240x80 | 158.93 ms | 12.30 ms | 151.32 ms | 3.95 ms | 0.00 % to 99.46 % | 246323 to 69 | 3893760 to 3893760 |
| glyph-churn | 400x120 | every frame failed | 20.10 ms | - | 9.30 ms | - to 99.95 % | - to 69 | - to 9736935 |
| idle-repeat | 80x24 | 45 µs | 6 µs | 0 µs | 0 µs | 100.00 % to 100.00 % | 1 to 1 | 0 to 0 |
| idle-repeat | 240x80 | 461 µs | 45 µs | 0 µs | 0 µs | 100.00 % to 100.00 % | 1 to 1 | 0 to 0 |
| idle-repeat | 400x120 | 1.14 ms | 116 µs | 0 µs | 0 µs | 100.00 % to 100.00 % | 1 to 1 | 0 to 0 |

What was slow was the text cache: 2048 entries keyed by an eighth of a pixel in both
directions, so ASCII alone overflowed it and 71 to 95 % of lookups rasterized again. It now
keeps four horizontal phases, baselines on whole pixels, and grows with the window; hits
keep their atlas slots.

`cpu` includes submission, and lavapipe draws on the CPU: once two frames are in flight a
submission waits for it, which is most of `cpu` where it exceeds `text` and all of the tail
(p95 of 400x120 full repaints is 100 ms, their text work about 12 ms at p99). At a cell height
that is not whole, rows that land a pixel taller or shorter than they were are drawn, not
moved: about one in eight at the default size, most of them at scale 1.25.

Comparing an unchanged 400x120 frame cell by cell takes 0.12 ms, so the renderer still
does that rather than trust the producer's damage.

Three offscreen renderers made and one frame drawn each (`--frames 1 --warmup 1 --workload
idle-repeat`): 1.25 s and a peak of 421 MiB before, 0.22 s and 172 MiB after. Installed
fonts were read at start; they are now mapped when text needs them.

Server memory (`perf-pane-memory.py`, release bmux, `/bin/sh` panes; RSS
includes the
~119 MiB binary and libraries, no swap was used):

| Step                                     | RSS     | Anonymous | Threads | glibc arenas |
| ---------------------------------------- | ------- | --------- | ------- | ------------ |
| idle (no panes)                          | 116 MiB | 48 MiB    | 57      | 31           |
| 1 pane                                   | 121 MiB | 49 MiB    | 59      | 31           |
| 10 panes                                 | 124 MiB | 53 MiB    | 78      | 31           |
| 50 panes                                 | 131 MiB | 60 MiB    | 159     | 31           |
| 100 panes                                | 138 MiB | 66 MiB    | 260     | 31           |
| after 50 x 4-pane sessions opened/closed | 168 MiB | 96 MiB    | 265     | 31           |
| 5 s later                                | 168 MiB | 96 MiB    | 265     | 31           |

Marginal cost of a fresh, quiet pane: about 220 KiB RSS and two threads. Opening
and
closing 200 panes that drew synchronized updates and a kitty image left 30 MiB
of anonymous
memory and 5 threads behind.

## Presentation path

The attachment never waits for a frame to be drawn. `NativeAttachHost::channel_with_receipts`
hands each composed frame to bterm's `NativeOutput::present` with a `PresentationReceipt`;
that call puts the frame in a single-slot mailbox (a frame the main thread has not taken yet
is replaced by the newer one and its receipt settled as superseded), wakes the main thread
and returns, so the attach loop goes straight back to forwarding keys. The main thread
renders the newest frame and settles the receipt with the actual result. Only a
`presented` settlement commits interaction authority (`PresentationAuthority::admit` /
`settle`): pointer, zoom and accessibility input addressed to a frame is accepted once that
frame is presented and no newer frame is still on its way, the same rule the synchronous
path enforced by blocking. Zoom targets of a delivered frame wait (staged) until it is
presented. `NativeAttachHost::channel` keeps the synchronous contract for presenters that
output inside the callback (mobile, tests).

While a frame's receipt is unsettled the attachment composes no further one: it goes on
forwarding input and applying output, and draws the newest state once when the receipt
settles (`attach/presentation_hold.rs`). Output faster than the display therefore costs one
composed frame per shown frame, and pointer input stays current between frames. The hold is
bounded (100 ms): past it a newer frame is composed into the mailbox, so a window stuck in
one slow frame shows current content next.

Redraw, animation and post-present polling run at one frame of the window's monitor
(`nominal_refresh_millihertz`, read at most once a second; 60 Hz when unknown or outside
20 to 500 Hz) instead of a fixed 16 ms. The renderer keeps one vertex buffer per frame in
flight (two) and waits only for the frame that last used the buffer it is about to fill,
two frames back, so the previous frame's GPU work overlaps the next frame's encoding.

Frames are rendered as soon as they arrive, not delayed toward the next vblank: the
latest-wins mailbox (here and in Mailbox present mode) already shows the newest content at
scanout, and wgpu and winit report no presentation timing to schedule against, so delaying
a frame by a guessed deadline could only add latency.

Two things hold a frame back (`app/output_pacer.rs`):

- **The display's rate.** In Mailbox present mode frames shown faster than the display
  refreshes replace one another unseen, so new output is shown at most once per refresh. One
  frame may come early, so a key's echo right after other output is still shown at once. Fifo
  waits for the display by itself, and `present_mode = "immediate"` is never held back.
- **A window nobody can see.** While the window is covered or minimized, in any present mode,
  nothing is drawn: a frame is taken about ten times a second and its receipt settled as
  superseded, never as presented, so the attachment neither waits for the window nor composes
  faster than that. Titles, bells, notifications and the clipboard go on. When the window shows
  again it draws what it showed last and asks for a fresh frame. macOS and X11 say when a window
  is covered. Wayland does not, but its compositor stops asking for frames: 250 ms without an
  answer count as covered, and one frame a second is shown even then, with
  `"immediate"` too: the one deliberate exception, so that a lost answer cannot freeze the window. A window that is resized, focused or pointed at counts as seen.
  Once the window is hidden, the attachment composes nothing and the server steps no animation
  for it. On Wayland they hear of it after a second of silence, from a compositor that has
  answered before, and new output is still composed about once a second.

`BTERM_RENDER_TELEMETRY=1` reports, per presentation line, `superseded` (frames replaced in
the mailbox or discarded while covered, lifetime), `queue_ns` (admission until the main thread took the frame) and
`output_ns` (the main thread's render and present). With `gpu_timed=1`, `gpu_frame_ns`
is how long the GPU itself took for the frame two before, on Metal for one up to four before
(with `gpu_timed=0` it is not known), `atlas_resets` counts
frames drawn twice because a texture atlas was full, and the line ends with the adapter, its
driver and the CPU's SIMD level. Before this path the attach thread was
blocked for `queue_ns + output_ns` of every frame; now admission costs it microseconds.

Observed on a real window (`scripts/perf-bterm-keys.py`, release build, Xvfb and lavapipe,
60 keys, machine load average about 40): the main thread took a frame about 0.2 ms (p50)
after the attachment published it, and drawing and presenting it took about 9 ms (p50)
more. Those 9 ms per frame are what the attach thread used to wait for before reading the
next key; it now reads keys throughout. (Absolute key-to-present times in that run were
dominated by the loaded machine's PTY echo, outside this path.)

## Fractional zoom acceptance and measurement

Whole-window zoom changes logical typography, then rerasterizes at the current
monitor scale. While a zoom moves (120 ms by default) the window shows the output
already drawn, scaled as a whole: nothing is laid out, rasterized or sent to the
attachment until it settles, and settled text is never a stretched texture. Pointers
are read against the scaled cells. Font size, line height, letter spacing, and DPI must produce one geometry for paint
and pointer inversion. A requested target is not a committed frame, and a
renderer geometry setter is not evidence of successful presentation.

The public-API acceptance suite is
`packages/bterm/tests/zoom_acceptance.rs`. It uses captured explicit
configuration, private temporary preference roots, deterministic bundled fonts,
and caller-supplied animation times. It requires neither a native window nor a
running companion and does not read host font installations for raster tests.
Run it with the repository toolchain when build capacity is available:

```sh
nix develop --command cargo test -p bterm --test zoom_acceptance
```

The tests cover fractional config resolution, unchanged companion identity,
exact-size/reset/step actions, animation retargeting and completion, reduced
motion, remembered targets and runtime isolation, corrupt preference handling,
keyboard press/repeat/release ownership, normalized wheel input, window-local
state, and size-distinct raster-cache entries. They do not measure frame time,
input-to-photon latency, visible fallback quality, or live application wiring.
A passing matcher test proves returned ownership, not that every application
caller obeys it. Native acceptance must establish those separate boundaries.

For a finite, opt-in check of the real native application/GPU path, use the
standalone example (it never starts a daemon or attaches to a user session):

```sh
nix develop --command cargo run -p bterm --example zoom_window_acceptance -- --window
```

`--window` is required. The example opens one owned window, wraps the real
`Application<AttachWorker>`, and injects synthetic input directly into its event
path. A separate producer prepares canonical full retained deliveries, delays
40 ms per attempt, and calls `NativeOutput::present_and_wait` (admission into the
window's mailbox, then a bounded wait for the frame's receipt). Its mailbox
retains one coalesced pending viewport, not a growing frame queue. Fifteen
stages
check zoom in/out (including repeats), reset from a non-default size,
modifier-wheel fractions, exact sizes, rapid final-target retargeting, and
native
reload at non-unit zoom. Reload changes base size and letter spacing, must
advance committed geometry generation, and must preserve the zoom ratio. An
invalid reload must retain the last usable geometry and bindings. A single
wrong-viewport delivery (generation `u64::MAX`, never a neighboring generation
that animation could make current) then exercises rejection without a commit and
application-scheduled retry to another successfully committed frame. Final
stages
reload a `0.01` minimum, request exact scale `0.01`, require actual new
committed
tiny geometry with at most 100,000 cells, observe convergence without idle
commit churn, and reset to verify normal-size recovery.
Successful application `presented` callbacks provide committed viewport/cell
metrics; the worker must receive only the deliberately unmatched control key,
never the zoom shortcuts. Nonzero letter spacing checks proportional scaling.
The example reports counters and exits on success, fails after a 60-second
execution budget, and has a 65-second process watchdog for stalled
callbacks/shutdown. Exit before completing every stage is failure.

This is actual GPU/application output evidence only when run successfully. It is
not a screenshot, OS event-injection test, display-completion measurement, or
claim about visible glyph quality. Empty damage after a successful commit must
produce no preparation, and `present_prepared(None, ...)` must return `Ok(None)`
without invoking its output callback. Rejected deliveries are counted and must
recover;
the harness injects provenance failure, not GPU/device failure, and does not
suspend the real OS window or exercise persistence. Its reload handoff tests
application consumption, not file-source discovery or attach command transport.
Those remain separate checks below.
Keep the test window on one display without resizing it during the run; DPI
changes fail the controlled comparison.

### Reported release fractional-zoom observation

The coordinator measured a finite 60-sample release `fractional-zoom` workload
at
1920×1280 physical pixels and DPI scale 2:

| CPU wall-time field |       Median | p95 (sorted index 57) |
| ------------------- | -----------: | --------------------: |
| `total_ns`          | 16.283021 ms |          21.461916 ms |
| GPU wait            |  1.501333 ms |           9.802958 ms |

These are CPU-side durations, including time spent waiting for the GPU, not GPU
execution timestamps, display latency, refresh completion, or input-to-photon
measurements. They are not a baseline comparison or evidence of a speedup.
Artifact identity and full run metadata remain coordinator-owned evidence.

The coordinator reported the fifteen-stage native application harness passing
with 24 committed outputs and two rejections. Tiny zoom committed 97,580 cells,
settled without commit churn, and recovered after reset. An earlier debug run
exceeded the original 15-second budget at reset; the budget is now 60 seconds
with unchanged behavioral assertions, allowing bounded 100,000-cell debug work.

For an isolated full-product native acceptance run:

1. Select an owned runtime and private config/state roots. Record artifact hash,
   effective typography, zoom settings, fonts, display DPI, and renderer backend.
   Do not attach to or inject input into a user's existing terminal.
2. Render a fixed terminal workload containing narrow/wide cells, combining
   marks, fallback glyphs, a cursor, selection, images, and pointer targets. Use
   exact sizes such as `15.25`, `16.0`, and `17.75`; repeat at non-integer DPI.
   Check that glyphs rerasterize and all presentation elements remain aligned.
   Include nonzero letter spacing to verify proportional whole-window scaling,
   including when the effective font size reaches a DPI-dependent cap.
3. Exercise primary-plus/minus/reset, repeats, modifier-before-key release,
   ordinary unmodified input, and fractional modifier-wheel input. Confirm zoom
   shortcuts do not also type or scroll the terminal and unmatched input follows
   its ordinary route. Verify focus loss and window isolation. Pinch and
   pane-local zoom are out of scope.
4. Rapidly reverse an animation mid-transition; check continuity, final exact
   size, and no animation-only wakeups after settling. Repeat with reduced
   motion and animation disabled. Check that pending/failed output does not
   install a different hit-test geometry from the last successful paint.
5. Close and reopen the owned window after persistence settles. Confirm the
   final target is restored, reset persists `1.0`, `remember = false` ignores
   saved targets, and another runtime/config selection does not borrow it.
   Use unchanged configuration for ordinary reopen/restore checks. There is no
   file watcher: exercise the explicit existing attach reload path to apply
   native typography/zoom edits while retaining the selected source locators.
   Verify BMUX/runtime, companion, and window-creation changes are refused; frozen
   snapshots must remain frozen. Confirm malformed preferences are reported and
   saving is disabled for that window without overwriting the corrupt file.
6. Exercise the configured minimum and maximum at each tested DPI. The current
   window integration caps effective font size to keep logical and physical raster
   sizes within `1..256`, while retaining the requested target. Verify capped
   behavior and restoration on a lower-DPI display separately from exact sizes.
   Treat clipped/misaligned output, stale hit targets, or input duplication as
   failures, not benchmark samples.
7. Delay output across multiple animation samples and inject presentation failure;
   verify eventual successful output after settling, no stale pointer delivery,
   coherent accessibility/IME geometry, and recovery without exhausting retries
   on superseded frames. Test suspend/resume and zero-sized windows mid-animation.
8. Contend the preference lock and inject save failure, both during debounce and
   close. Saves use a bounded worker and up to three retries; close waits at most
   200 ms and reports an unretained target on timeout. Check these bounds and
   latest-target ordering separately from the store's isolated round-trip tests.

For timing comparisons, keep fonts, profile, DPI, telemetry, workload and input
sequence fixed. Separate cold font selection/cache fill, steady exact-size
rendering, animated transitions, rapid retargeting, and settled idle. Fractional
animation can generate many distinct raster sizes: inspect bounded cache usage,
CPU rasterization time, upload bytes and GPU atlas churn rather than assuming a
cache hit at every sample. Repeated use of one exact size should be measured
separately from a sweep through unique sizes. Preference file IO must remain off
the rendering/input hot path and be debounced rather than run per animation
sample. Telemetry stage timings do not establish actual display completion.
Report distributions and failures with the evidence requirements below; do not
claim a zoom performance improvement from headless correctness tests.

## Build selection and optimized baseline

`cargo xtask bterm build/run` defaults to the development profile. Select an
optimized complete immutable bundle explicitly:

```sh
nix develop --command cargo xtask bterm run --profile release
# Optimized with symbols for a separate profiling experiment:
nix develop --command cargo xtask bterm build --profile profiling
```

The selected profile applies to the frontend, companion, and declared helpers.
`dev` maps to Cargo's `debug` output directory; other profiles retain their
names. Managed runtime identity does not change with the build profile.
Changing only the outer `cargo run --release` optimizes xtask, not its product.
Use the same profile throughout a timing experiment. The comparison below uses
`release` (opt-level=3, one codegen unit, no LTO), not the development profile.

The release profile keeps `panic = "unwind"`: bterm hosts plugins in process,
and the plugin loader and SDK catch a plugin's panic at their boundaries
(`catch_unwind` in `packages/plugin/src/loader/scoped/` and
`packages/plugin-sdk/src/abi.rs`) so a failing plugin does not take the window
down; `panic = "abort"` would turn every such panic into a crashed window, and
Cargo cannot set the panic strategy for one binary of the workspace. Thin LTO
for `release` is not yet measured against its build time.

Renderer benchmark build, from the workspace root (do not override the Nix
target directory):

```sh
nix develop --command cargo build --locked --release \
  -p bterm_native_renderer --example native_render_workloads
```

`BTERM_RENDER_TELEMETRY=1` enables bounded renderer summaries on product stderr
every 120 presentation attempts (disabled by default). Summaries include stage
timings, resource counters, and p50/p95/p99 for the last 128 attempts; they
contain no terminal text or image contents. Errors still fail output; enabling
diagnostics never acknowledges frames.

## Isolated native workload

`packages/bterm-native-renderer/examples/native_render_workloads.rs` is an
ordinary Cargo auto-discovered example using existing dependencies; no manifest,
renderer source, or `lib.rs` wiring is required. It creates its own main-thread
native window and renderer. It neither starts a companion nor connects to any
BMUX runtime, launches a PTY, or reads/writes managed runtime state. It requires
explicit `--window CASE` opt-in; do not run it during concurrent native testing.
Use a disposable desktop/login session if window/focus interference matters.

Run **one case per process**, then repeat the sequence at least five times on
each revision, alternating baseline/candidate order. For example:

```sh
nix develop --command cargo run --locked --release \
  -p bterm_native_renderer --example native_render_workloads -- --window warm-text
```

Cases:

| Case             | Work and interpretation                                                                                                                                                       |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cold-text`      | Eight frames, fresh renderer/font caches/device per frame; initialization reported separately. OS font/driver caches are not flushed.                                         |
| `warm-text`      | Five warmup frames, 60 repeated full retained text frames. Exercises raster-cache reuse and GPU upload/submission.                                                            |
| `changing-text`  | Same bounds, revision text changes each frame.                                                                                                                                |
| `scroll`         | Every row's source line advances each frame; scrolling-like repaint, **not** a PTY scroll or scroll-blit benchmark.                                                           |
| `resize`         | Alternates full and three-quarter surface dimensions, recomputes bounded presentation geometry. Synthetic renderer reconfiguration, **not** an OS resize-latency measurement. |
| `scale`          | Alternates current OS scale and 1.5 times that scale, recomputes cell geometry. Not an actual monitor transition.                                                             |
| `static-png`     | Stable PNG payload encoded once before timed painting; warm samples must decode zero times.                                                                                   |
| `static-image`   | Stable caller-owned image key/content: one 128×128 RGBA image over text.                                                                                                      |
| `changing-image` | Same key, alternates two image payloads. Measures replacement, not unbounded accumulation.                                                                                    |
| `idle`           | Initial commit followed by `Damage::None` transactions: no paint/output callbacks or GPU submissions. Measures idle transaction overhead, **not** event-loop idle CPU/power.  |

Non-cold cases exclude five warmups and record 60 samples. The harness retains
only one previous/staged presentation and at most 60 timing records. Viewports
are capped at 80×24 cells, scene admission at 128 entries/2 MiB, drawable axes
at
4096 pixels, and reported OS scale at 0.5–4. A 120-second deadline is checked
at
frame entry; it cannot interrupt a blocked driver/event-loop call. The
coordinator should impose an external process deadline for unattended runs.
Closing, suspension, invalid geometry, or renderer failure aborts the run,
except
for the explicitly bounded initial occlusion handling described below. No
successful CSV is emitted until all requested samples succeed. No target is
silently substituted.

### Native picture frames

`packages/bterm-native-renderer/examples/native_picture_showcase.rs --measure`
presents the resample showcase's live component through fixed projections
(uniform scale, a 30 degree rotation, a perspective tilt, and both), each for
10 warmup and 60 measured frames drawn natively and then resampled into cells,
and prints the medians as CSV: `paint_ms` (paint, record and resample) and
`render_ms` (renderer CPU and GPU wait, excluding surface acquisition and the
present call). Measurements are in the plan's F7 section.

```sh
nix develop --command cargo run --locked --release \
  -p bterm_native_renderer --example native_picture_showcase -- --measure
```

### Native startup and rejected acquisitions

The platform creates a hidden window and only calls `set_visible(true)`
**after**
the application's `Resumed` callback returns. It forwards redraw/focus/resize
notifications, but does not expose window visibility or `WindowEvent::Occluded`
notifications to this example. A redraw request from inside `Resumed` therefore
does not prove that the window has reached the compositor.

The example returns from `Resumed` without presenting, waits 50 ms on a finite
helper thread, and uses the platform wake proxy to request a later event-loop
redraw. Early redraws are ignored while this deferral is pending. This delay is
only scheduling/backoff, **never** evidence of visibility or successful output.
A successful renderer surface output is the drawable evidence. Focus or nonzero
size alone is not used as proof of successful presentation.

Before the first successful frame only, the exact renderer error
`window cannot be seen` is logged and deferred through another wake.
There are at most 40 startup deferrals, including the initial one; exhaustion
fails the run. Every rejected transaction passes through `present_prepared`'s
failure path and does not advance iteration, warmup, timing samples, or
committed
interaction metadata. Cold cases recreate their renderer on the next attempt;
warm cases retain caches warmed by rejected attempts, and the rejection count
must be retained with evidence. Once any frame succeeds, further occlusion is a
hard failure, not silently dropped sampling. Other errors never enter this retry
path. Stderr records each rejection and the deferral/rejection counts at the
first successful surface output. Persistent occlusion must not produce CSV.

Text/image fixtures are synthetic producer input to the existing authoritative
`PresentationState::prepare_bounded` path, not a replacement scene schema. The
caller invokes renderer output through `present_prepared`; errors propagate
before metadata commit. No application interactions are routed by the harness.
Display-free example unit tests cover real fixture changes, scene bounds,
failed-output retention, idle suppression, and strict startup-error
classification.

## Evidence and timing limitations

Stdout is CSV emitted only after completion:

```text
case,sample,setup_ns,configure_ns,prepare_ns,output_commit_ns,submitted,text_cpu_ns,image_cpu_ns,gpu_wait_ns,gpu_validation_ns,total_ns,atlas_upload_count,atlas_upload_bytes,cpu_vertex_allocations,cpu_vertex_allocation_bytes,quad_count,vertex_bytes,gpu_vertex_allocations,gpu_vertex_bytes,image_cache_hits,image_cache_misses,image_decode_count,text_cache_hits,text_cache_misses
```

Stderr identifies case, physical drawable size, OS scale, font size, bounds,
warmups, and sample count. Keep it with CSV. `setup_ns` is renderer construction
(cold samples); `configure_ns` is synthetic resize/scale plus geometry work;
`prepare_ns` includes fixture construction and bounded retained preparation;
`output_commit_ns` includes renderer output and caller commit. Idle measured
samples must all have `submitted=false`; all other cases must have `true`.
These are CPU wall-clock durations, potentially including swapchain blocking,
**not GPU completion times, input-to-photon latency, or real terminal
throughput**.
No artificial GPU wait is inserted by the harness. Do not sum percentiles across
columns. Renderer telemetry is explicitly enabled on every renderer, including
cold recreations. Successful `PresentReport::telemetry` provides each frame's
measurements directly, with no cumulative subtraction or percentile polling.
Idle frames have zero telemetry fields because no renderer call occurs; they do
not repeat the initial frame's measurements. Missing telemetry on a submitted
frame aborts the run rather than silently emitting zeros.

`text_cpu_ns` and `image_cpu_ns` include projection and upload enqueue work;
`gpu_wait_ns` measures renderer device polling, `gpu_validation_ns` subsequent
error-scope resolution, and `total_ns` the renderer attempt, not caller commit.
These timings overlap `output_commit_ns` and are not additive independent
stages.
Atlas uploads are bitmaps not held from an earlier frame.
CPU/GPU vertex allocation counters describe requested vertex allocations, not
all renderer allocations or resident GPU memory; allocation bytes sum requested
capacities, including reallocations. `quad_count`/`vertex_bytes` describe the
frame's instances (one of 44 bytes per quad). The API does not expose a separate GPU vertex-upload
byte counter. Keep telemetry enabled identically in baseline and candidate;
its instrumentation overhead is part of these measurements.

Capture exact Git revision and dirty diff (including concurrent lanes), Nix
lock/toolchain identity, profile, OS/hardware/GPU, adapter/backend if available,
display resolution/refresh/scale, power mode, font environment, executable
SHA-256, command, exit status, stderr and CSV. Save evidence outside the
checkout.
Use an explicit built executable path and hash for repeat runs after locating
the Nix-selected Cargo target directory; never substitute an installed Bterm.
Report per-process medians/p95s and cross-process variation, not a single best
sample. Do not claim a speedup until both revisions have complete successful
runs under comparable conditions.

Real input latency needs a separate isolated full-product test: timestamp an
owned injected input at ingress, correlate its authoritative retained delivery
and successful output, and separately measure display completion externally if
claiming input-to-photon. This harness deliberately does not fabricate such a
metric. Likewise, true event-loop idle CPU/wakeup evidence needs a
fixed-duration
no-input isolated process observation; the `idle` case is only a transaction
micro-workload.

## Shared pipeline diagnostics and measurement boundaries

With `BTERM_RENDER_TELEMETRY=1`, Bterm also reports identity-correlated producer
contention, UI queue residence, output callback time, input admission/residence,
composition, and output acceptance. Output histories retain 128 scalar samples;
input histories retain 256. Disabled input metrics avoid diagnostic clocks,
locks, and sample storage. No terminal text, image payload, or key contents are
recorded by these summaries. Logical payload counters are not allocator or RSS
measurements.

Surface acquisition, encode/submit, GPU wait/validation, and present-call time
are separate stages. Present-call return and nominal monitor refresh do not
prove physical visibility or input-to-photon latency. Failed output never gains
interaction authority; neither enqueue nor telemetry acknowledges output.
Wake events service new output without replaying an unchanged retained frame;
actual exposure redraws and viewport fencing remain intact.

Display-free measurement entry points:

```sh
nix develop --command cargo run --release -p bmux_terminal_grid \
  --example replay_prefix_benchmark
nix develop --command cargo test -p bmux_cli --test native_echo_integration
nix develop --command cargo test -p bmux_cli --test native_echo_integration \
  -- --ignored --nocapture
python3 scripts/test-perf-owned-process.py
```

The echo fixture launches an isolated real daemon and native key input, then
matches complete retained-output acceptance. Its timer starts before input
admission. It does not exercise native GPU output or the display. A debug-build
96-sample run measured p50 16.92 ms, p95 21.47 ms, p99 21.82 ms; without an
identical baseline echo fixture this establishes a diagnostic baseline, not a
speedup.

For owned process-tree observations, use an explicit executable and isolated
configuration/state (never attach the sampler to an existing runtime):

```sh
python3 scripts/perf-owned-process.py --seconds 30 --interval 0.2 \
  --output /tmp/owned-resource-run.json -- /absolute/path/to/test-executable
```

The sampler records executable SHA-256 and bounded-duration numeric samples,
discards workload stdin/stdout/stderr, and cleans up its owned process group.
Children escaping that group are not contained. Summed RSS can double-count
shared pages, excludes GPU memory, and is not physical footprint; `ps` CPU is a
gauge, not CPU time or energy. Compare identical sampling configurations.

### Preliminary shared-path comparison

Against baseline `f9aebbe8`, an optimized 200-iteration/20-warmup
`sample-tui-runtime-render` pair measured p50 8.02 → 4.48 ms and p99
9.57 → 4.60 ms with identical structural counts and no runtime faults.
This synthetic shared TUI workload is not full-product responsiveness evidence.

Interleaved parser runs retained protocol prefix-buffer reuse but dropped the
grid double-buffer optimization after larger-chunk grid regressions. The
smaller isolation measured plain one-byte protocol parsing 3.25 → 1.20 ms,
32-byte protocol parsing 0.359 → 0.292 ms, and 8192-byte protocol parsing
0.226 → 0.226 ms. Grid timings remained mixed (one-byte 19.51 → 20.54 ms;
32-byte 15.03 → 14.83 ms; 8192-byte 14.89 → 15.01 ms). These are local
microbenchmark observations, not proof of universal improvement. No accepted
ordinary-bmux/Bterm end-to-end, idle CPU, or process-tree memory improvement is
established by these results; further optimization remains measurement-gated.

## Validation commands

Run the required Nix clippy before full nextest, then machete. Also explicitly
run the example's display-free tests
because examples are not necessarily included by the default nextest target set:

```sh
nix develop --command cargo clippy --all-targets -- -D warnings
nix develop --command cargo nextest run --no-fail-fast
nix develop --command cargo machete --with-metadata
nix develop --command cargo test -p bterm_native_renderer --example native_render_workloads
```

Then build/run the isolated optimized workload cases above, serially. Additional
CLI/runtime or plugin checks are the coordinator's responsibility if other lanes
change those areas.

## Initial measured evidence (not a latency claim)

Apple M4, macOS 27.0.1, 1920×1280 drawable, scale 2, 80×24 cell ceiling;
optimized finite harness, 60 retained warm samples per process. Initial baseline
and candidate runs used the same non-PNG cases. A candidate-only PNG case was
added afterward; it has no comparable baseline. Values below are medians from
one baseline/candidate process pair, not a statistically established speedup.

| Metric                                          | Baseline | Candidate |
| ----------------------------------------------- | -------: | --------: |
| Warm text CPU                                   |   306 µs |    247 µs |
| Warm text atlas upload bytes/frame              |   41,040 |         0 |
| Warm text GPU vertex allocations/frame          |        1 |         0 |
| Warm text synchronous GPU wait                  |  1.29 ms |   0.94 ms |
| Warm text output transaction                    | 16.35 ms |  16.28 ms |
| Static RGBA image CPU                           |    18 µs |     29 µs |
| Static RGBA upload bytes/frame (including text) |  106,576 |         0 |
| Static PNG CPU (candidate only)                 |        — |     16 µs |
| Cold-text output transaction                    |  8.91 ms |  10.12 ms |

All ten candidate cases completed successfully. Warm static PNG and RGBA
samples reported one decoded-cache hit and zero decodes per frame. Warm uploads
and GPU vertex allocations were zero. Raw-image content hashing/exact comparison
adds CPU cost; cold construction also regressed in this pair. These costs are
explicit tradeoffs, not hidden by the upload reduction. Output remained display
paced near 16.4 ms. No input-to-display, visual-equivalence, or real idle CPU
result has been established. Repeat independent runs and larger/cache-pressure
workloads before further optimization or a user-perceived speedup claim.

Keep full redraw and synchronous completion/validation. This evidence does not
justify changing CPU reconstruction architecture or acknowledgement timing.
