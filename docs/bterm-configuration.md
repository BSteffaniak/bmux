# Bterm configuration

## Scope

Bterm is a native frontend for BMUX, not a second execution or plugin manager.
BMUX plugins continue to own commands, tabs, splits, workspaces, execution, and
permissions. Native window configuration must not create or reorder those
resources.

Configuration inspection describes selected inputs and policy. It does not
establish that a companion launched, an attachment succeeded, or native
decorations rendered correctly.

## Configuration sources

The Bterm file is a superset: it accepts the BMUX configuration alongside
Bterm-owned native window settings. A separate BMUX configuration file is not a
prerequisite for a self-contained Bterm configuration.

There are two source families:

- **BMUX:** host `BMUX_CONFIG_DIR/bmux.toml`, then the `BMUX_CONFIG` file overlay,
  then `BMUX_CONFIG_TOML` inline TOML, then `--bmux-config PATH`.
- **Bterm:** host `BTERM_CONFIG_DIR/bterm.toml`, then the `BTERM_CONFIG` file overlay,
  then `BTERM_CONFIG_TOML` inline TOML, then `--config PATH`.

Within each family, the implemented source order is base, primary, mutable
state,
environment file, environment inline TOML, CLI overlay, then explicitly selected
scoped-local files.
Inline text is captured once under the same byte/document bounds as files. Empty
text is a present empty document, not an absent source. Diagnostics never echo
its contents; inspection identifies its named origin instead of inventing a
file.
Relative paths in inline documents use the captured working directory, which
otherwise makes no difference: a window started elsewhere with the same text has
the same companion and saved sessions. Explicit
managed roots, slots, and clean sandbox captures do not import ambient inline
variables. A private effective snapshot can retain already-selected values; that
is not authority to rediscover the original host environment on reload.
Later supplied fields replace earlier fields; absent fields remain inherited.
Bterm's mutable state file is `config-overlay.toml` in its selected state
directory.
`BTERM_BASE_CONFIG`/`BMUX_BASE_CONFIG` select base inputs; the corresponding
`*_NO_BASE_CONFIG` switch suppresses the environment-selected base input.

Resolve family composition and profiles independently, then apply the BMUX
family over the BMUX fields of the Bterm superset. Only the Bterm family
supplies
`[bterm]` native settings; `[bterm]` in BMUX inputs is ignored. Thus a partial
BMUX
overlay replaces its supplied BMUX fields without erasing other superset fields.
Do not deserialize each file with defaults
and then merge: that would let an omitted field erase a supplied value. An
explicit `false`, `0`, or empty collection is a value, not absence. Defaults
belong
after family/profile composition. Profile composition uses BMUX's existing
`[composition]` model, including `active_profile`, profile inheritance,
auto-selection, and `layer_order`. A forced profile applies independently to
both families. Profile selection and diagnostic fields are separate from
arbitrary configuration values.

An explicitly selected overlay that is missing, unreadable, or malformed must
fail. It must not silently become an optional source or fall back to host state.
Source-relative paths must retain their source context through composition.

`--no-bmux-config` disables ordinary host BMUX configuration inheritance; it
does
not disable BMUX itself or erase BMUX settings provided in the Bterm file.

## Superset file example

The native configuration type accepts `[bterm.window].decorations` and
`[bterm.window].present_mode`.
The shared resolver also accepts ordinary BMUX fields in the same document:

```toml
[general]
scrollback_limit = 5000

[bterm.window]
decorations = false
```

`[bterm.window].present_mode` chooses how the window paces frames. The default,
`"auto"`, uses the lowest-latency mode that never tears: mailbox presentation where
the graphics driver supports it, otherwise vsync with a single frame queued.
`"immediate"` shows each frame as soon as it is drawn, without waiting for vertical
blank, for the least latency at the cost of possible tearing; where the driver
cannot present immediately it falls back to `"auto"`. Bterm logs the mode it chose
on startup (`bterm: surface present mode ...`).

```toml
[bterm.window]
present_mode = "immediate"
```

This file controls new windows, not an existing window's native chrome.
An inherited BMUX `general.scrollback_limit` overrides
that field; use the no-host-inheritance policy for a self-contained superset.
Unknown native settings are rejected rather than silently ignored.

## Managed and external runtime policy

`--managed-root ROOT` selects a complete persistent root and is self-contained
by default. Ambient host configuration must not leak into an explicitly selected
root. Configuration inheritance is a separate authority decision from selecting
a companion executable. Passing a root does not authorize adopting another
runtime, rewriting host configuration, or stopping a running companion.

Managed runtime transports use `run/<kernel-boot-uuid>/` below the root on Linux
and macOS; `config/`, `data/`, and `state/` remain durable. Runtime socket paths
are length-limited, so use a short absolute root. Existing
lifetime/compatibility
checks still apply; configuration must not bypass them.

`--runtime-root ROOT` selects an external runtime, attach-only. Its explicit
`runtime/` layout is not migrated or repaired. Configuration inspection for an
external root must not require a bundled companion, contact its endpoint, or
start a replacement runtime. Closing a window detaches; it does not stop
executions or the companion.

## Read-only inspection

Inspect configuration with:

```sh
bterm config explain
```

It must resolve the same captured configuration inputs used by startup and emit
JSON without opening a window, initializing a renderer, connecting to an
installed runtime, or starting a companion. Inspection must not create root
folders, sockets, locks, snapshots, configuration files, or default files.
Missing selected inputs and invalid execution contexts must remain errors even
in inspection mode.

The successful JSON output is a diagnostic summary, **not a configuration
dump**.
It includes a configuration generation, native window settings, source
provenance,
a redacted BMUX marker, and an `execution` object. Execution mode is `standard`
(the ordinary BMUX runtime, selected with `--runtime` or
`[bterm.attach].runtime`),
`managed`, `external`, `slot-attach`, or `sandbox-attach`, with selected
configuration, runtime, data, and
state paths. Arbitrary configuration values and environment contents are not
part
of this JSON summary.

Malformed TOML diagnostics identify the selected source without reproducing its
contents. Paths and profile identifiers in successful output may still be
sensitive; review diagnostics before sharing them.

An explanation is not evidence of successful runtime startup.

## Explicit slot attachment

`bterm --slot NAME --slots-manifest /absolute/path/slots.toml` selects only that
manifest's named slot and attaches to its endpoint. It never launches a managed
companion, adopts an ambient slot selector, replaces an endpoint, or falls back
to ordinary host roots. Both flags are required together and conflict with
explicit runtime, companion, managed-root and sandbox selection. Config/state,
data, logs, and runtime locations come from the selected slot; its declared base
inheritance is preserved. The selected binary must exist and be executable, but
is not executed. The existing slot resolver is evaluated during startup against
the captured process environment; a changed/sanitized snapshot is rejected.
Inspection reports these roots without creating state or contacting the server.

## Reload behavior

Bterm has no command that rereads its configuration, and it does not watch
files.
A window runs with the configuration it captured at startup, scrollback and
other
BMUX settings of its attachment included: edits take effect the next time bterm
is started. Frozen sandbox/effective snapshots remain frozen; their source
configuration is not discovered again.

## Sandbox handoff and state isolation

Sandbox execution is attach-only and requires a validated descriptor, selected
with `--execution-context PATH` or `BTERM_EXECUTION_CONTEXT`. Bterm does not
start
or recover a companion from the descriptor's BMUX executable. Explicit runtime
roots, companion selection, and CLI configuration overlays conflict with this
handoff; new overlays require a new sandbox snapshot.

A BMUX sandbox may supply a captured application execution context. Recognition
must happen before stripping environment selectors or selecting Bterm defaults.
A valid handoff supplies explicit configuration, runtime, data, state,
temporary,
and home paths, plus a validated BMUX artifact identity. That artifact is not a
Bterm executable and is not automatically a verified Bterm companion bundle.

Clean sandbox configuration and a captured development snapshot are distinct
policies. A snapshot must be used as captured, not rediscovered from the host.
Partial selectors, a missing or malformed descriptor, unsupported versions,
changed snapshot/artifact identities, or conflicting explicit roots must fail
closed. They must not retry against the ordinary user runtime or configuration.
A borrowed sandbox root does not confer cleanup or termination authority.

Child environments must be constructed from the captured policy rather than
merging ambient BMUX/Bterm selectors back in. Host configuration and state paths
must remain untouched.

**Isolation here is execution/configuration namespace isolation, not an OS
security sandbox.** It is not a filesystem access-control boundary and does not
protect the host from arbitrary shell commands. Handoff consistency checks do
not authenticate a malicious owner of the sandbox directory. OS confinement,
where needed, requires a separate security mechanism.

## Typography and zoom

Typography and zoom are Bterm presentation policy, not BMUX resource or
companion configuration. Whole-window zoom remains the default. Pane-scoped
controls change content typography inside the existing pane allocation; they
do not change split ratios, decorations, or federated arrangements. Pinch
gestures are not supported.

```toml
[bterm.typography]
size = 16.0
# family = "Your installed monospace family"
fallback = []
line_height = 1.0
letter_spacing = 0.0

[bterm.zoom]
remember = true
show_scale = true
# step = 1.1
# min_scale = 0.5
# max_scale = 3.0

[bterm.zoom.animation]
enabled = true
reduced_motion = false
duration_ms = 120
easing = "ease_out"

[bterm.zoom.wheel]
enabled = true
modifiers = ["primary"]
sensitivity = 0.1
```

Bterm captures these settings at startup: start it again to use edited ones. See
[Reload behavior](#reload-behavior). Zoom shortcuts change window-local target
state independently of declarative configuration.

`size` is a logical-pixel font size, including fractional values such as
`15.25`;
it is not a point size or framebuffer-pixel size. Zoom multiplies the logical
size; monitor DPI is applied separately. Fractional sizes are rerasterized, not
rounded to integer font sizes or implemented by stretching an old glyph bitmap.
`line_height` multiplies natural line metrics, and `letter_spacing` adds logical
pixels per terminal column, not per glyph. Both participate in the same scaled
geometry used for text, cursor placement, images, and pointer mapping. Raster
cache sizes may use subpixel buckets (currently 1/64 physical pixel); that is
not
integer font-size stepping, and layout geometry remains continuous.

Logical letter spacing scales with the effective zoomed font-size ratio,
including
DPI-induced font caps; line height remains a dimensionless multiplier.

An omitted `family` uses bundled primary faces. `fallback` specifies ordered
installed families before remaining platform fallback. Missing installed
families
must not make a configuration depend on another machine's font availability;
exact glyph coverage and appearance still depend on the selected fonts. Family
names cannot be blank, contain control characters, or exceed 256 bytes; at most
16 fallback names are accepted. Configuration accepts size `4..128`, line height
`1..4`, and letter spacing `0..32`, all finite.

### Zoom

A zoom is a ratio of `size`, 1.0 being 100 %. There is no smallest or largest one
unless `min_scale` or `max_scale` is set. Text gets as small and as large as the
window can draw it: down to letters about four pixels high in a full 4K window
(750,000 cells; a smaller window goes further), up to four columns or one line
in the window. Zooming ends exactly there, so the first step back always shows.
A window that shrinks shows less than was asked for, and shows it again once it
grows.

Keys go from one round percentage to the next: 50, 67, 75, 90, 100, 110, 125,
150 and so on. Everything else is exact and never rounded: a typed number,
`set_scale`, `set_size` (a font size in logical pixels) and the wheel. With
`step` set, every key makes text that many times larger or smaller instead.

While the zoom changes, the window shows it for a moment, such as
`125 % · 20 px`: the percentage of `size`, and the font size in logical pixels.
At an end it says which one: the smallest or largest that can be drawn, or your
own limit. A pane's zoom shows on that pane. `show_scale = false` turns this
off.

Click the number, or press Ctrl+Shift+9 (Cmd+9 on macOS), to type one: `125`,
`125%` or `20px`. Enter sets it, Esc closes it, and Up and Down change it by one
percent (by ten with Shift). Shift+Enter gives every open bterm window the same
text size, also those with another font size configured. No key pressed there reaches a pane. With Alt as
well, the shortcut is for the focused pane. In `bindings` this action is
`{ action = "edit" }`.

### Pane-scoped controls

This implementation is not yet end-to-end accepted. Captured-scrollback zoom
uses immutable capture-bound rows, palette and images, with source-anchored
selection; missing or mismatched captures reject presentation rather than
showing
a different source. Transformed accessibility and IME geometry is prepared and
committed with output. A real-daemon two-pane/two-view fixture verifies local
zoom and failed-output authority preservation, but does not exercise a native
Bterm window. Real-application visual acceptance, native IME/screen-reader
checks, mixed-DPI validation, and Linux native validation remain outstanding.

Pane zoom ships with primary-Alt-plus/minus/reset/number keyboard shortcuts for the
focused pane (Ctrl+Shift+Alt on Linux) and primary-Alt-wheel zoom for the pane
under the pointer.
`primary`
is Command on macOS and Control elsewhere; Alt is Option on macOS. Plus accepts
`=` and `+` for both scopes.

Set `scope = "pane"` on custom keyboard bindings or wheel policy to select pane
content rather than the whole window. Omitted keyboard binding scopes remain
window-scoped for compatibility. For example:

```toml
[bterm.zoom]
bindings = [
  { key = "=", modifiers = ["primary"], action = { action = "in" } },
  { key = "-", modifiers = ["primary"], action = { action = "out" } },
  { key = "=", modifiers = ["primary", "alt"], scope = "pane", action = { action = "in" } },
  { key = "-", modifiers = ["primary", "alt"], scope = "pane", action = { action = "out" } },
  { key = "0", modifiers = ["primary", "alt"], scope = "pane", action = { action = "reset" } },
]

[bterm.zoom.wheel]
scope = "pane"
modifiers = ["primary", "alt"]
```

Keyboard actions select the committed focused pane. Wheel actions select the
pane under the pointer without changing focus. Reset removes that pane's extra
scale, preserving whole-window zoom. The effective content size is the base
logical size multiplied by window and pane scales; display DPI remains separate.
Duplicate key/modifier combinations are invalid even when their scopes differ.

Normal-screen content reflows from structured source rows in the local view.
Zoom does not resize the shared application's PTY or make the application format
its output for the local width. Alternate-screen applications instead use the
existing authorized execution-resize path. Native alternate-screen sizing keeps
its existing last-writer policy: simultaneous views can resize the same
application; pane zoom does not create exclusive resize ownership. Bterm also
reconciles a saved pane scale when displayed content enters the alternate
screen or its allocation changes, so zooming before launching a full-screen
application uses the same sizing path as zooming inside it. Reconciliation is
bounded and stops after convergence; it does not continuously fight another
attachment's sizing. Rejected or timed-out requests retain zoom intent and emit
a diagnostic rather than replaying unacknowledged resizes.

For deliberate restoration, `bterm --view-binding work-left` names a local
preference namespace. Restoration still requires a matching currently committed
pane/source binding under the selected runtime and configuration. This label is
not an execution capability. Windows without a view binding retain independent,
ephemeral pane preferences. Reusing a label deliberately shares the saved
namespace, not live zoom state or input authority.

### Keyboard, wheel, and exact sizes

`primary` means Command on macOS and Control elsewhere. Default shortcuts are
Command-plus (`=` or `+`, including Command-Shift-`+`), Command-minus and
Command-`0` on macOS, and Ctrl+Shift with the same keys elsewhere: plain
Ctrl+`-`, Ctrl+`=` and Ctrl+`0` belong to programs in the terminal (readline's
undo, editors), as in other terminals. A binding names a key's character with
Shift held or without it: Ctrl+Shift+`-` matches a `-` binding although the key
types `_`. Reset means scale `1.0`, returning to the configured base
size, not a hard-coded 16-pixel font. Steps multiply the target by `step` rather
than adding an integer to the font size. Scales are clamped to the configured
bounds, which must include `1.0`.

Replace the binding list to customize shortcuts. Actions use a tagged table;
`set_size` takes an exact logical size, while `set_scale` takes a ratio:

```toml
[bterm.zoom]
bindings = [
  { key = "=", modifiers = ["primary"], action = { action = "in" } },
  { key = "-", modifiers = ["primary"], action = { action = "out" } },
  { key = "0", modifiers = ["primary"], action = { action = "reset" } },
  { key = "s", modifiers = ["primary"], action = { action = "set_size", value = 17.75 } },
  { key = "z", modifiers = ["primary"], action = { action = "set_scale", value = 1.25 } },
]
```

Keys are single logical characters; modifier lists match exactly. Supported
modifiers are `primary`, `control`, `alt`, `shift`, and `super`. At most 64
bindings are accepted; duplicate effective key/modifier combinations are errors.
An empty binding list disables keyboard zoom. A matched press, its repeats, and
its release belong to zoom and must not also reach terminal input, even if the
modifier is released before the key. Focus loss clears held shortcut state.
Unmatched input retains its ordinary BMUX route.

Wheel zoom requires primary-Alt by default, targets the hovered pane, and is
enabled. Primary-only and unmodified scrolling stay on their ordinary routes.
To restore window wheel zoom, set `wheel.scope = "window"` and
`wheel.modifiers = ["primary"]`. One wheel
line equals 40 pixels; normalization clamps each event to 32 lines in either
direction. The normalized amount times `sensitivity` is a fractional step count.
Horizontal-only or non-finite vertical deltas do not change scale. Set
`wheel.enabled = false` to leave wheel input on its ordinary route. No pinch
recognition is implied by pixel-wheel support.

### Animation, remembered targets, and presentation authority

Animation defaults to 120 ms with `ease_out`; `linear` and `ease_in_out` are
also
available. Interpolation is logarithmic in scale. Retargeting starts from the
current animated sample, avoiding a jump back to the previous target. Animation
stops requesting frames at completion. Set `enabled = false`, `duration_ms = 0`,
or `reduced_motion = true` for immediate changes. Reduced motion is an explicit
configuration choice, not a claim of automatic OS accessibility detection.

`remember = true` restores the last requested target, not a mid-animation
sample.
Preferences are separate from declarative TOML, under the selected Bterm state
root in `window-zoom-preferences.json`. Their identity includes ordered selected
configuration source locators, profile/scope selectors, and the selected stable
runtime target. Native typography edits do not themselves change that identity
or the companion's runtime configuration identity. Different selected runtime
targets do not share a preference entry. Windows sharing an entry use the last
successfully saved target; in-flight animation and held keys remain
window-local.
Restored targets are clamped to current limits; `remember = false` starts at
`1.0`.
The preference format accepts any positive finite target; current zoom bounds
are applied by the controller, not encoded as a preference-format size limit.
Corrupt or unsupported preference data is reported; the window starts from the
default target with saving disabled for that window, preserving the original
file. Saves are debounced
by 250 ms and performed on a bounded worker, with up to three retries after
failure. Close waits at most 200 ms for the worker/final target and reports a
missed deadline; last-target persistence is not guaranteed after that deadline.

A target or animation sample is not proof of output. Painting and interaction
must use the geometry from the same successfully presented output; failed or
pending changes cannot advance hit testing independently. Configuration
inspection and headless acceptance tests do not establish native GPU output,
OS shortcut delivery, persistence-worker scheduling, or visible animation
smoothness. See [the performance protocol](bterm-performance.md) for measurement
boundaries and native acceptance checks.

## Native decorations

The native platform's creation-time `WindowOptions::decorations` defaults to
`true`; `false` requests no native titlebar/chrome. This is native window
policy,
not BMUX tab-bar or terminal presentation configuration. Removing chrome also
removes its titlebar controls and drag affordance. It does not change plugin
resource authority. Existing windows do not restyle through a live setter.

The platform forwards the request to its native window backend on macOS and
Linux; a window manager/compositor may affect the visible result. Configuration
inspection reports the requested policy, not the compositor's visible result.

## Window

```toml
[bterm.window]
width = 960.0          # logical pixels, when no remembered size applies
height = 640.0
remember_size = true   # open at the size the last window closed at
maximized = false
fullscreen = false
app_id = "bterm"       # Wayland app_id / X11 WM_CLASS, for docks and window rules
```

The window's title is the title the program in the focused pane of the shown tab
set (`OSC 0`/`OSC 2`), else what runs there, else its directory's name, as the
tabs plugin reports it. On GNOME Wayland, which draws no server-side titlebars,
Bterm draws its own (winit's Adwaita decorations).

A closing window that is neither maximized nor fullscreen saves its size in
`window-size.json` under Bterm's state directory; the next window opens at it.

Window shortcuts are matched before keys reach the attachment, so the program in
the pane never sees them:

```toml
[bterm.keyboard]
toggle_fullscreen = ["ctrl+shift+f11"]  # ctrl+super+f on macOS
toggle_maximized = ["ctrl+shift+f10"]
new_window = ["ctrl+shift+o"]           # super+n on macOS; another window, at the start screen
option_as_alt = "both"                 # macOS: "both", "left", "right" or "none"
```

`option_as_alt` makes Option act as Alt on macOS, so `alt+1` bindings work,
instead of typing composed characters (`¡`), dead keys (Option+E) included.

## Keyboard

Keys keep what a terminal would report beyond the key: numeric keypad keys are
keypad keys (their own key numbers for programs using the kitty keyboard
protocol; what they type for others, in application keypad mode too), media keys and
modifiers pressed alone reach programs that asked for them with the kitty
keyboard protocol, and the left and right modifiers are told apart. Those
programs get a key by its unshifted name (Ctrl+Shift+`-`, not Ctrl+`_`) and, when
they ask for alternate keys, by what it types with Shift and on a US keyboard, so
their shortcuts work on other layouts.

## Clipboard and selection

Ctrl+Shift+C (Command-C on macOS, or a Copy key) copies the selection; with
nothing selected it does nothing. Ctrl+Shift+V (Command-V, a Paste key) pastes.
Shift with the left button selects text even over a program that takes the
mouse (an editor, `htop`). On Linux a finished selection becomes the primary
selection, and a middle click focuses the pane under the pointer and pastes it there
(with Shift, over a program that takes the mouse too). A double click selects a word (letters, digits and
the characters paths and URLs are made of), a triple click the line; dragging
after either extends the selection, and releasing copies it as a dragged
selection is: only with `behavior.mouse.selection_release` set to `copy` or
`copy_and_exit`, as the default (`auto`) copies on release only in a terminal.

Dragging past the top or bottom edge of a pane scrolls it and extends the
selection, faster the further the pointer is past the edge. A selection may be
longer than the screen: copying it reads the rest from the history in the
background, and the status says when it is done. When history the selection
covered was dropped meanwhile, or the text is larger than the clipboard takes
at once, the status names how many lines were copied.

Ctrl-click (Command-click on macOS) opens a hyperlink: an `OSC 8` link, or a
URL printed as plain text (`https://`, `http://`, `file://`, `ftp://`,
`mailto:`). The pointer shows a hand over `OSC 8` links.

## Cursor and colors

Programs choose the cursor's shape and blinking (`DECSCUSR`) and color
(`OSC 12`); where they leave it to the terminal Bterm draws:

```toml
[bterm.cursor]
shape = "block"            # "block", "underline" or "bar"
blink = false
blink_interval_ms = 530
blink_timeout_seconds = 15 # stop blinking this long after the last key or output; 0 never
# color = "#e0e0e0"        # the foreground color when unset
# text_color = "#101010"   # text under a block cursor; the background when unset
```

An unfocused window draws a hollow, steady cursor. The terminal attach path
passes the pane's cursor style on to the outer terminal and restores the
terminal's own on detach.

The palette is BMUX configuration, so what panes report to programs that ask
(`OSC 10`, `OSC 11`, `OSC 4`) is what Bterm draws:

```toml
[behavior.terminal_colors]
foreground = "#bfbfbf"
background = "#1a1a1a"
palette = ["#000000", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5",
           "#666666", "#f14c4c", "#23d18b", "#f5f543", "#3b8eea", "#d670d6", "#29b8db", "#ffffff"]
```

Unset, the pane terminal profile's colors are reported and drawn (`#bfbfbf` on
`#1a1a1a` for `bmux-256color`). A program can set colors of its own for its
pane: palette entries (`OSC 4`) and the default foreground and background
(`OSC 10`, `OSC 11`), reset by `OSC 104`, `OSC 110` and `OSC 111` or a full
terminal reset. They recolor what is on the pane's screen, in Bterm and in
terminals attached with `bmux attach` alike, and are what the pane then reports.

Once a theme is chosen in the Appearance panel, panes are drawn in the theme's
foreground, background, cursor and selection; the panel's switch "Panes use the
theme's colors" turns that off. A theme file may also give the 16 ANSI colors
(`palette = ["#...", ...]`); a light theme without them gets ones that can be read
on its background. Colors a program chooses itself are never changed.

Programs are told what is really shown. In order: the theme's colors if panes
use them, `behavior.terminal_colors`, the colors of the terminal running `bmux
attach` (asked with `OSC 10` and `OSC 11` when it starts, not on Windows), and last
the profile's. So a program in a white terminal now hears white, not `#1a1a1a`. One
that subscribed to changes (mode 2031) is told once the colors have settled, and
only when they differ. A session open in two windows goes by the one used last.

The panel fades from one theme to the next, except with reduced motion and over
ssh, where a slow link would only show the end later. It knows ssh by
`SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY`; where these are missing, as after
`sudo`, it fades.

## Bell and notifications

```toml
[bterm.alerts]
visual_bell = "always"   # flash on the bell: "always", "unfocused" or "never"
attention = true         # urgency hint / dock bounce while another window has focus
bell_command = []        # e.g. ["canberra-gtk-play", "--id", "bell"] for an audible bell
notifications = "always" # desktop notifications: "always", "unfocused" or "never"
```

The window shows what BMUX's alert gate admits: pane bells by
`behavior.bell_action`, the agents plugin's alerts (which keep the tab you are
looking at quiet while the window has focus), and notifications programs send
(`OSC 9`, `OSC 777;notify`, kitty's `OSC 99`) from tabs you are not looking at.
Notifications go to the desktop's notification service (`org.freedesktop.Notifications`
on Linux, Notification Center on macOS). On macOS they are posted through
`osascript`, so they appear as Script Editor's: allow, mute or style them under
that name in System Settings, not under Bterm's, and clicking one opens Script
Editor rather than the window.

## The start screen

Each build of Bterm, and each BMUX configuration, has a companion server of its
own. A new window therefore asks what to open: a session that runs, on the server
of whichever build started it, one that such a server saved, or a new one. The
session used last is chosen already, so Enter goes on where you left off.

A session here is everything that is open together: all its workspaces, their
tabs and their panes. Each is one card, which shows the tab used last, the other
tabs beside it, and the workspaces below.

- A running session is joined where it runs. Its server is not restarted,
  replaced or reconfigured, also when it is of another build.
- A saved session is brought back by this build's server: its panes return where
  they were, with shells in their folders. It stays saved for the build that
  saved it, and is only brought back once that build's server has stopped.
- A running session of another build can move to this one: `ctrl r`, and again to
  confirm. That ends the other build's server and **every** program in the
  session; its panes then open again here, with shells in their folders.
- "Always do this" does the same at every launch, without the screen: go on in the
  session used last, bring back the one saved last, or start a new one. When that
  is not possible, the screen is there again.

| Key | What it does |
| --- | --- |
| arrows | choose another session |
| letters | find a session by its tabs, workspaces, folders or programs |
| `enter` | go into the chosen one |
| `ctrl a` | always do this |
| `ctrl r` | move a running session of another build to this one |
| `tab` | another scene |

The mouse can choose, go in and turn "always" on, and assistive technology reads
and presses what is shown. Holding `space` looks closer at the chosen session.
Where the system asks for less motion, the scenes stand still.

`bterm --start-screen`, and the key for a new window (`super+n` on macOS,
`ctrl+shift+o` elsewhere), show it however that was set. `--session`, `--runtime`,
`--runtime-root`, slots and sandboxes name what to open, so nothing is asked.

What was chosen is kept in `start.json` in Bterm's state directory. Settings
override it:

```toml
[bterm.start]
on_launch = "ask"        # or "continue", "saved", "fresh"
scene = "deep-space"     # or "living-light", "retro-glass", "night-city", or "random" for another each time
```

## Attaching to your BMUX server

By default Bterm runs its own managed companion server. To use the sessions of
the server `bmux attach` uses, name its runtime:

```sh
bterm --runtime default
```

or in configuration:

```toml
[bterm.attach]
runtime = "default"
```

This attaches only; it never starts a server. A managed companion inheriting
the host's `bmux.toml` does not start remote access (`bmux.connections`
`remote.auto_start`), whose address the host's own server holds, unless
`[bterm.companion] remote_access = true`.

### Paired computers

A computer that is paired with your bmux is there in Bterm's panes too, and one
that you pair in Bterm is there in every bmux: `bmux connect`, `bmux remote` and
`bcode machine` have the same ones everywhere. To them, Bterm and bmux are one
device: `bmux remote revoke` there refuses both.

```toml
[bterm.companion]
pairings = "auto"
```

- `auto`: those of your bmux, unless Bterm has paired computers of its own already.
- `shared`: those of your bmux. Bterm's own are kept, but not used.
- `import`: begin with a copy of them, which then changes by itself. It is made
  once, and only if Bterm has none yet.
- `separate`: only Bterm's own.

It takes effect when a window opens. A companion with a `--managed-root` or
another state directory, or one that does not inherit bmux's configuration,
always has only its own, as sandboxes and slots do. What connects *to* this
machine is no part of this: each server has its own host key and trusted
devices.
