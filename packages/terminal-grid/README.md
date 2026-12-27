# bmux_terminal_grid

Neutral structured terminal grid primitives for bmux. The crate stores parsed
terminal rows, style runs, cursor state, alternate-screen state, and soft-wrap
metadata so retained scrollback can be reflowed on resize without replaying raw
PTY bytes.

## OSC 22 state and queries

`ProtocolState.pointer_shapes` retains independent main/alternate 16-entry
stacks
as `Copy` state. Screen transitions preserve both stacks; terminal reset clears
both. Empty setters replace only the active top with unset. Stack-only mutations
advance `revision`, not `content_revision`; queries do not mutate terminal
state.

`TerminalGridStream::process_with_pointer_queries(bytes, |query, current| ...)`
invokes its callback synchronously for each completed query in parse order.
`query` excludes `22;?`; `current` is the active canonical requested shape (or
unset), not host hover state. Ordinary `process` ignores query notifications.
The caller supplies default/grabbed policy and routes encoded replies only to
the originating execution. The separate protocol engine must not answer from
another pointer stack.

Snapshots/deltas carry complete stacks, including inactive/unset entries, in
`protocol`; `pending_bytes` preserves incomplete OSC 22 syntax and overflow
state.
Hydration reconstructs parser continuity without applying operations or emitting
replies. Oversized OSC 22 strings are ignored wholesale. Legacy non-OSC-22
string
decoder behavior is unchanged. Pointer state is version 1 with validated fixed
storage; a missing legacy field defaults empty, while corrupt or unsupported
explicit state fails decoding. Transport owners must negotiate pointer-aware
snapshot support rather than assume an older consumer preserves unknown fields.

## Kitty keyboard flags

`ProtocolState.keyboard_modes` keeps the kitty keyboard protocol's progressive
enhancement flags as independent main and alternate 8-entry stacks
(`bmux_terminal_protocol::keyboard_mode`). The grid and the
`TerminalProtocolTracker` apply `CSI > flags u` (push; a full stack evicts its
oldest entry), `CSI < n u` (pop; popping past the bottom resets the flags) and
`CSI = flags ; mode u` (set, modes 1 to 3) to the active screen's stack.
`CSI u` stays restore-cursor and `CSI ? u` changes nothing (the protocol engine
answers it from `TerminalGrid::keyboard_flags`). Entering a cleared alternate
screen (1047, 1049) starts its stack empty; leaving it keeps the main stack.
DECSTR keeps the flags, RIS clears both stacks. Unknown flag bits are dropped.

The field is not part of `ProtocolState`'s serde form (frames encode that
positionally). Snapshots carry it as `GridSnapshot.keyboard_modes`, absent while
empty. Frames carry it in a trailing section with frame version 3, written only
while a stack is non-empty: every other frame stays version 2, which replicas
from before the keyboard protocol still apply, and a version 2 frame clears a
replica's stacks. Attach clients encode keys from the replica's flags.

## Focus events

`ProtocolState.focus_events` is mode 1004, by which a program asks to be told
when it gains and loses focus. Snapshots carry it as `GridSnapshot.focus_events`,
absent while it is off. Frames carry it as a flag of their header, which replicas
that predate it ignore. The grid only keeps the mode: whoever knows where the
focus is sends the events (the pane runtime, for panes).

## Alternate scroll

`ProtocolState.alternate_scroll_off` is mode 1007 turned off; the mode is on by
default. While it is on, the wheel sends cursor keys to a program that shows the
alternate screen and does not take the mouse (attach clients send them). It is
carried as focus events are.

## Saved cursors

Each screen has a saved cursor of its own (DECSC, `CSI s`, mode 1048), with the
style, character sets, origin mode, autowrap and pending wrap DECRC restores.
Mode 1049 saves and restores the main screen's, so what a program saves on the
alternate screen does not move the shell. DECSTR clears the active screen's, RIS
both. Snapshots carry the alternate screen's as
`GridSnapshot.saved_alternate_cursor`, absent while it saved none. Frames do
not carry it: a replica is kept by frames alone and never parses a DECRC, and a
frame version for it would lock out older replicas.

## Embedding a transcript

Keep the `TerminalGridStream` at the execution dimensions. Feed recorded output
and
execution resize events in order. **Do not call `resize` for presentation-only
changes**: it changes parser geometry, retention, and alternate-screen cells.

```rust
use bmux_terminal_grid::{ContentBudget, GridLimits, TerminalGridStream};

let mut stream = TerminalGridStream::new(80, 24, GridLimits::default()).unwrap();
stream.process(b"a long command output line\r\n");
let budget = ContentBudget { cells: 100_000, bytes: 8 * 1024 * 1024 };
// Choose an identity unique to this source/content capture.
let mut content = stream.grid().capture_content(42, 100, budget).unwrap();
content.prepare(20, budget).unwrap();
let narrow = content.tail(28, budget.bytes).unwrap();
let anchor = narrow.anchors.first().copied();
content.prepare(60, budget).unwrap();
if let Some(anchor) = anchor {
    let row = content.resolve(anchor).unwrap();
    let restored = content.window(row..row + 28, budget.bytes).unwrap();
    assert!(!restored.rows.is_empty());
}
```

`capture_content` copies only the requested logical tail, joins soft
continuations
across history and the live screen, and excludes unused trailing rectangle rows.
It preserves styles (IDs refer to the source palette), explicit hard breaks, and
wide-cell boundaries. It does not reconstruct text that the application omitted.

A caller owns and reuses each capture. A width index costs O(captured cells)
work
and O(projected rows) metadata on a width change. Only one index is cached; a
same-width preparation is O(1). Window projection touches selected cells rather
than scanning the prefix of a long logical line. Capturing and indexing have
explicit cell-work and byte allowances; window allocations are also charged.
Exhaustion returns `HistorySliceError::BudgetExhausted`, not partial success.
A giant logical line that exceeds capture allowances requires an explicit larger
budget or an unavailable presentation; this API does not silently clip a logical
prefix. The older revision-fenced history-slice API remains available for
streaming
export; it is not required for repeated transcript projection.

Anchors identify logical columns **within one capture**, not durable terminal
identities. Reuse them across width changes. On live edits, eviction, reset, or
recording replacement, create a new capture identity; resolving an old identity
fails. `revision()` exposes the captured content revision for caller
invalidation.
`has_more_above`, `has_more_below`, and `history_truncated` distinguish a
selected
window from missing source history. This is not a persistent snapshot format.

For live previews, use `grid.capture_viewport(identity, budget)` instead of
`capture_content`. It captures only the main viewport, joins its soft-wrapped
rows, and retains the blank cursor row needed for live sizing. It never copies
pending history, even when a long logical line crosses the viewport boundary.
`viewport_prefix_continues()` identifies that case: the visible fragment starts
at capture-local logical `(line: 0, column: 0)`, and widening cannot reveal its
hidden prefix. Anchors and width preparation work identically to content
captures. Alternate mode returns `Unavailable`; choose positioned cropping
there.

For positioned output, use `screen_window(columns, rows, budget)` instead. It
crops the active screen without reflow, accepts horizontal offsets, and blanks
clipped wide-glyph fragments. Narrowing then widening does not destroy source
cells. Applications own overflow indicators, horizontal navigation, and the
choice between main-history projection and active-screen presentation.

`ContentRows.sources` parallels `rows` and `anchors` with half-open logical
source ranges. Their end columns count source cells, not display width: a wide
glyph projected at width one still consumes two logical columns. Empty lines
have equal start/end anchors but represent a visible row; `continues`
distinguishes
soft continuation (including outside the capture) from a hard end. An exclusive
end is range metadata, not necessarily a resolvable content anchor. Consumers
must not reconstruct these ranges from painted text. Range metadata is included
in the projection allocation budget and does not scan unselected line prefixes.

For positioned selection, `screen_window_with_sources` adds one source-column
range per row, the content revision, and flags for blanked left/right wide-glyph
fragments. Display columns map by adding the source range start, including
implicit blanks; blanked fragments must not be copied as partial source glyphs.
The existing `screen_window` remains available without metadata overhead.

The generic `bmux_tui_components::terminal_viewer` uses these primitives for its
bounded compatibility renderer. Performance-sensitive live consumers should
retain the stream and capture themselves instead of passing cumulative bytes to
that stateless convenience component on every draw.

## Plain-text logs of unbounded output

`content_text` gives the plain text of what the grid retains. For a complete log
of output longer than the scrollback limit, call
`TerminalGrid::collect_evicted_text(true)` and drain `take_evicted_text` as
output is processed: it returns the text of history lines as they leave the grid
(past the limit, or cleared by erasing scrollback or a reset), formatted as
`content_text` formats lines. What was taken, followed by `content_text` at the
end, is the whole log, however small the grid's history.

## Source-aware selection and copy

`ContentProjection::selection_window` returns per-cell display-column geometry
and UTF-8 byte ranges scoped to the capture and logical line. These are separate
from logical-column anchors: a wide glyph at display width one still exports all
of its UTF-8 bytes, and combining characters remain with their source cell.
Offsets are indexed once during capture, remain stable across width changes, and
selected windows do not scan line prefixes. Metadata and cell work are budgeted.

Use `export_text(capture, line, bytes, budget)` to copy those intervals. It
rejects
foreign captures, non-cell-aligned boundaries, and insufficient budgets. It does
not invent newlines: join soft-wrapped fragments of one logical line directly;
insert the caller's chosen separator only between hard-ended logical lines.
Empty lines have an empty byte interval and retain their line identity. Export
is normalized terminal text, not the original ANSI stream.

For positioned screens, `screen_selection(revision, columns, rows, budget)`
returns admitted text plus per-cell geometry and byte ranges in the full source
row. `byte_start` locates the returned text in that row. Implicit blanks count
as
spaces; clipped wide-glyph fragments have neither text nor selectable geometry.
Scanning the source prefix to determine byte offsets is charged against the work
allowance, but the prefix is not copied. Retain returned data with the committed
frame, and reject old selection against a newer content revision. None of these
APIs changes terminal state or creates a durable selection identity.
