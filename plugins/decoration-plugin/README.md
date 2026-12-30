# bmux_decoration_plugin

The decoration plugin for BMUX. Owns all pane visual styling (borders,
focus highlighting, decoration characters, animated effects). Depends on
the windows plugin API for pane lifecycle state, and exposes its own
typed API via `bmux_decoration_plugin_api` for other plugins to query
and adjust the decoration style.

## Built-in styling

The plugin ships four built-in border styles (`none`, `ascii`, `single`,
`double`) plus a handful of bundled themes under `assets/themes/`
(`hacker`, `cyberpunk`, `minimal`, `pulse-border`, `rainbow-snake`,
`performance`). ASCII is the default, matching the characters the core renderer
falls back to when no theme is active.

## Startup ready gate

By default, attach startup waits briefly for `bmux.decoration` to publish its
initial `scene-published` ready signal before drawing the first frame. Tune or
disable that gate with plugin settings:

```toml
[plugins.settings."bmux.decoration"]
startup_ready_gate = true
startup_ready_timeout_ms = 2000
```

Set `startup_ready_gate = false` to skip the wait entirely.

## Lua scripting (`decorate(message)`)

Themes can attach a Lua script that emits paint commands each animation
tick. The `scripting-luau` feature is enabled by default; consumers that
want a stub build can opt out via `default-features = false`.

Attach a legacy whole-theme script from your theme:

```toml
# ~/.config/bmux/themes/my-theme.toml
[plugins."bmux.decoration"]
script = "pulse"                      # bundled name OR filesystem path

[plugins."bmux.decoration".animation]
kind = "pulse"
hz   = 30                             # ticks per second; no upper clamp
```

Theme authors can also expose named, user-composable components. Users layer
components relative to other component ids rather than writing numeric
z-indexes:

```toml
[plugins."bmux.decoration".components."performance.border"]
script = "performance_header"
entrypoint = "border"

[plugins."bmux.decoration".components."performance.header"]
script = "performance_header"
entrypoint = "header"
above = ["performance.border"]

[plugins."bmux.decoration".components.snake]
script = "rainbow_snake"
above = ["performance.border"]
below = ["performance.header"]
```

Later theme layers can disable or reorder individual components by id:

```toml
[plugins."bmux.decoration".components.snake]
below = ["performance.header"]

[plugins."bmux.decoration".components."performance.header"]
enabled = false
```

### Performance header readout

The `performance` header (` CPU 12% MEM 340M P 4 `) describes the pane's whole
process tree: the process the pane spawned and every descendant of it.

* `CPU` is the tree's CPU time as a share of the whole machine (all cores
  together are 100%), the same value the heat color is computed from. Activity
  Monitor and `top` instead show per-process figures where one busy core is
  100%.
* `MEM` is the tree's summed resident memory, in MiB, or GiB from 1 GiB up.
* `P` is the number of processes in the tree.

Work a pane's program delegates to processes outside its tree (a daemon, a
server, another pane) is not counted. A pane without a live sample shows
` CPU -- MEM -- P -- `; system-wide totals are never shown in its place. The
performance plugin samples on the most frequent active watch interval (one
second by default, 500 ms to 60 s), refreshing only per-process CPU and memory,
and each sample repaints the header.

### Composing performance colors with pulse

The bundled theme is named `pulse-border`. The old `pulse-demo` name remains a
deprecated lookup alias, not a separate picker entry. Explicit user themes named
`pulse-demo` still take precedence. The `pulse` script and `pulse.border`
component IDs are unchanged.

Both themes remain independent: `performance` paints steady CPU-colored borders
and headers; `pulse-border` pulses lime/cyan on the focused pane. To connect
them,
use this in your BMUX config (no combination theme file is needed):

```toml
[plugins.settings."bmux.theme"]
appearance_themes = ["performance"]
component_themes = ["performance", "pulse-border"]

[plugins.settings."bmux.theme".components."performance.border"]
enabled = false

[plugins.settings."bmux.theme".components."pulse.border"]
below = ["performance.header"]

[plugins.settings."bmux.theme".components."pulse.border".settings]
color-source = "performance-colors-v1"
heat-mode = "cpu-memory"
memory-green-percent = "5"
memory-yellow-percent = "15"
memory-orange-percent = "30"
memory-red-percent = "50"
period-ms = "2000"
smoothing-ms = "500"
brightness-min = "0.6"
brightness-max = "1"
```

Performance supplies the existing `bmux.performance/metrics-state` access grant
(and `bmux.performance/theme-header-state`, the header settings its header
script reads);
pulse consumes only the channel declared by its color provider. Missing
snapshots
fall back to lime/cyan; missing total system RAM contributes no memory heat.
Unavailable pane metrics retain performance's system-metric fallback. Memory is
measured against total physical system RAM, not against recent growth.

Set `all-panes = "true"` in pulse settings to animate all panes (default:
focused
only). Component targets can further restrict that set. Pulse period, smoothing,
and brightness are animation settings; `heat-mode` (`cpu` by default or
`cpu-memory`) and increasing memory thresholds belong to the performance color
provider. The same heat settings can be applied to performance's border/header
components without animation. The composed header above keeps its original CPU
color. Growth-sensitive pulse speed is not enabled.

`bmux.module(name)` loads only compiled-in, versioned decoration modules—never
filesystem paths or external packages. `performance-colors-v1` exposes
`state_channel`, `metrics(snapshot, pane)`, `heat(snapshot, pane, settings)`
(0–100),
and `color(heat)` (RGB channels). Providers do not paint or animate. Unknown
modules and unsupported heat modes fail explicitly. Each script owns its module
instance; no cross-component mutable globals are shared.

### Script resolution

The `script = "..."` value is resolved in this order:

1. An absolute path is read directly.
2. A relative path containing `/` or `.` is read relative to the user's
   config directory (`~/.config/bmux/` on Unix).
3. A bare stem (no slashes, no dots) matches a bundled script by name.
   The plugin ships `pulse` and `rainbow_snake`; see
   `assets/decorations/` for the sources.

### The `decorate(message)` contract

Scripts must define a global `decorate(message)` function. Render messages
return paint commands grouped by pane id:

```lua
function decorate(message)
    if message.kind ~= "render" then
        return nil
    end
    return { surfaces = { [message.panes[1].id] = {} } }
end
```

Render messages carry:

| Field             | Type       | Meaning                    |
| ----------------- | ---------- | -------------------------- |
| `message.kind`    | `"render"` | Message type               |
| `message.time_ms` | `u64`      | Ms since plugin activation |
| `message.frame`   | `u64`      | Monotonic frame counter    |
| `message.panes`   | `array`    | Visible pane snapshots     |

Each pane has `id`, `rect`, `content_rect`, `focused`, `zoomed`, and
`status`. Event messages use `message.kind = "event"` and carry
`message.event.source`, `kind`, `delivery`, `snapshot`, and `payload` so
scripts can cache plugin-defined signals.

Paint-command tables carry a `kind` string plus the variant fields; the
supported kinds are `text`, `filled_rect`, `gradient_run`, `box_border`, and
`semantic_border`. `semantic_border` is the ergonomic choice for adaptive
chrome: provide `fallback_glyphs`, `thickness_px`, and optional capability
predicates, and the renderer selects the best available path for the attached
terminal while preserving the glyph fallback.

```lua
table.insert(cmds, {
  kind = "semantic_border",
  rect = pane.rect,
  z = 10,
  fallback_glyphs = "thick",
  thickness_px = 3,
  radius_px = 2,
  style = { fg = bmux.rgb(255, 180, 90), bold = true },
})

-- Explicit advanced branch. The text renderer skips this unless Kitty
-- graphics and cell pixel metrics are known; pair it with an ungated or
-- inverse-gated fallback command for deterministic behavior everywhere.
table.insert(cmds, {
  kind = "semantic_border",
  rect = pane.rect,
  z = 10,
  fallback_glyphs = "thick",
  thickness_px = 3,
  when = { all = { "graphics-kitty", "cell-pixels" } },
  style = { fg = bmux.rgb(255, 180, 90) },
})
```

Any paint command may also carry a `pulse`, a colour change the attached
client runs by itself between scenes: its RGB colours breathe along a sine
once every `period_ms`, scaled to `min` (0–1) at the trough and `max` at the
crest, the foreground blending toward `crest` when given. The script is not
rendered again for each frame of the breath, only when what it draws changes,
and a client draws the breath only while someone can see it (its window
visible and focused).

```lua
table.insert(cmds, {
  kind = "box_border",
  rect = pane.rect,
  glyphs = "thick",
  style = { fg = bmux.rgb(57, 255, 20), bold = true },
  pulse = { period_ms = 2000, min = 0.6, max = 1, crest = bmux.rgb(0, 255, 200) },
})
```

Animation ticks (`[animation] hz`) pause for an attached client whose
window nobody can see: it is covered, minimized or suspended (the clients
plugin's `clients-visible-v1`). A visible bterm window without focus keeps
moving; other terminals cannot say that they are covered, so there ticks pause
without focus.

When `bmux_decoration_plugin_renderer` and the attach pipeline are built with
`image-kitty` and the attached terminal reports Kitty graphics, alpha support,
and cell pixel metrics, semantic borders emit pixel-backed border segments via
the attach renderer's generic terminal-graphics compositor. Sixel and iTerm2
inline images are intentionally not used for semantic borders because they do
not provide safe transparent overlay semantics for pane chrome. Unsupported
terminals deterministically fall back to the configured Unicode/text border
glyphs.
See `assets/decorations/pulse.lua` for a fully-worked example.

### `bmux.*` helper table

The sandbox injects a `bmux` global with:

* `bmux.log(level, msg)` — routed through the plugin's tracing bridge.
* `bmux.rgb(r, g, b)` — returns a color table shaped for the scene
  protocol's `Color::Rgb` variant.
* `bmux.named(name)` — named-palette color (e.g. `"bright_white"`).
* `bmux.hsl_to_rgb(h, s, l)` — standard HSL→RGB conversion returning
  a `(r, g, b)` tuple.
* `bmux.call_service(request)` — calls a declared plugin service and
  returns its decoded JSON-shaped response table.

### Declaring plugin data access

Decoration scripts do not receive broad plugin access by default. A theme
must declare the exact state channels, event channels, and service calls the
script may use under `[plugins."bmux.decoration".script_access]`:

```toml
[plugins."bmux.decoration"]
script = "my-decoration"

[plugins."bmux.decoration".script_access]
state_channels = ["example.metrics/pane-state"]
event_channels = ["example.metrics/pane-event"]

[[plugins."bmux.decoration".script_access.services]]
capability = "example.metrics.read"
kind = "query"
interface_id = "metrics"
operation = "pane"
```

State and event subscriptions are delivered to `decorate(message)` with
`message.kind == "event"`. The decoration plugin forwards the payloads as
opaque Lua tables; it does not interpret domain-specific data.

```lua
local latest = {}

function decorate(message)
    if message.kind == "event" then
        latest[message.event.source] = message.event.payload
        return nil
    end

    local pane = message.panes[1]
    local metrics = bmux.call_service({
        capability = "example.metrics.read",
        kind = "query",
        interface = "metrics",
        operation = "pane",
        payload = { pane_id = pane.id },
    })

    return { surfaces = { [pane.id] = {} } }
end
```

Service calls are denied unless `capability`, `kind`, `interface`, and
`operation` exactly match one of the declared grants. This keeps decoration
scripts generic and lets plugins own their own typed APIs.

### Sandbox

The mlua `StdLib` set is pared down to `STRING`, `MATH`, `TABLE`,
`UTF8`, and `COROUTINE`. `io`, `os`, `package`, `require`, `debug`, and
`dofile` are not reachable. The host `print` function is replaced by
`bmux.log`.

### Performance tracking

Each `decorate()` invocation is timed. A rolling P95 over the last 60
frames is compared against a soft threshold (8 ms by default); when the
threshold is crossed the plugin emits a `WARN` log at most once per
minute. There is no hard budget — users with expensive scripts own the
CPU cost.

## Try it

The `pulse-border` bundled theme exercises the full scripting path.
Activate it through the `bmux.theme` plugin; no additional files are
required.

## Opting out

Scripting is on by default. The Luau backend is gated by the
`scripting-luau` feature on this crate (on in `default`) and by the
`decoration-scripting` feature on `bmux_cli` (on in its `default`,
which the `bmux` binary inherits automatically). To build a `bmux`
without the Luau dependency:

```
cargo build --bin bmux \
    --no-default-features \
    --features "bmux_cli/bundled-fonts bmux_cli/bundled-plugins bmux_cli/compression bmux_cli/kitty-keyboard bmux_cli/image-protocols"
```

The resulting binary falls back to a stub backend: themes that set
`script = "..."` log a warning at activation and render with their
static border/badge settings.
