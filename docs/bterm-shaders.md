# Shaders in bterm

bterm can draw its window, or single panes, through shaders: an old cathode ray tube, bloom, a
cursor that glides, panes that dim when you leave them. Ghostty's custom shaders work as they are.
You can write your own and change everything while bterm runs.

Without a shader nothing of this costs anything: no textures, no extra pass and no extra frames.

## Try it

`bmux appearance effects`, typed in a bterm window or chosen from the command palette (Ctrl+Shift+P,
then "Appearance"), shows every shader with its presets. The window draws the one under the cursor
at once; Enter keeps it, Esc puts back what was there. `^A` adds a shader to the ones in use, and
`^E` has a slider for everything. What you keep is there in every window and after a restart.

When a shader leaves nothing readable, [there is a way out](#when-you-can-read-nothing).

The commands do the same for as long as the window is open:

```sh
bmux shaders toggle crt        # the tube, on and off
bmux shaders use crt amber     # one of its presets
bmux shaders set crt.curvature=0.12 crt.glow=0.8
bmux shaders enable vignette --over focused-pane
bmux shaders off               # draw none, also in new windows; `on` brings them back
bmux shaders reset             # back to the configuration
```

`bmux shaders panel` opens the panel too, and you can [bind a key to it](#keys).

`bmux shaders list` names every shader (it asks the bterm beside `bmux`, as `bterm shaders list` does) and `bmux shaders status` says what each window draws, how
long the GPU takes for it and what is wrong. Except for `off`, changes made with
commands last until the window closes or you choose other effects in the panel. `bmux shaders preset save NAME` keeps the stack under a
name.

You can also write them in `bterm.toml`. They are drawn until you keep others in the panel, and
again after "As configured" there:

```toml
[[bterm.shaders.stack]]
shader = "crt"
preset = "subtle"

[[bterm.shaders.stack]]
shader = "focus-dim"
target = "unfocused-panes"
```

## When you can read nothing

Effects you keep come back with every window, so one that makes the text unreadable does too. Two
ways out need no reading, also after a restart:

- `bmux shaders off`, typed blind in the window or in any other terminal, draws none in the windows
  that are open, and in those you open later. `bmux shaders on` brings them back, and so does
  choosing effects in the panel. To get rid of them for good, open the panel (`bmux shaders panel`): its first card is "No effects", and
  Enter keeps that.
- `enabled = false` under `[bterm.shaders]` in `bterm.toml` draws none in any window, whatever was
  kept. An open window follows as soon as the file is saved, and a new one starts that way.

## Built-in shaders

| Shader         | What it does                                                               |
| -------------- | -------------------------------------------------------------------------- |
| `crt`          | A cathode ray tube: curved glass, raster, phosphor, afterglow, bezel       |
| `scanlines`    | Only the lines                                                             |
| `bloom`        | Light that spreads from bright text                                        |
| `vignette`     | Darker corners                                                             |
| `chromatic`    | Colours that part towards the edges                                        |
| `film-grain`   | Moving grain                                                               |
| `pixelate`     | Large pixels                                                               |
| `cursor-trail` | The cursor glides to its new place                                         |
| `focus-dim`    | Dims panes without focus                                                   |
| `bell-flash`   | Lights the edges when the bell rings                                       |
| `color-vision` | Shifts colours that are hard to tell apart with a colour vision deficiency |

The presets of `crt`:

| Preset       | Looks like                                                     | Moves     |
| ------------ | -------------------------------------------------------------- | --------- |
| `subtle`     | Light lines and a little glow, flat, for working all day       | on change |
| `amber`      | An amber monochrome monitor                                    | always    |
| `green`      | Green phosphor with a long afterglow                           | always    |
| `white`      | White phosphor, as in a black and white television             | always    |
| `apple2`     | A home computer: big dots on a green monitor in a plastic case | always    |
| `vt220`      | A sharp green office terminal                                  | on change |
| `ibm3278`    | Mainframe green: bright, steady, heavily curved, burned in     | on change |
| `futuristic` | Flat, cold and full of light, with a scanning band             | always    |
| `off-axis`   | A colour television pushed to one side, with poor reception    | always    |

Clicks, selections and links follow the curve of the glass: what you see under the pointer is what
you hit.

## Configuration

All of it goes in `bterm.toml` and is read again when the file changes.

```toml
[bterm.shaders]
enabled = true         # false draws none, whoever asks
from_theme = true      # also draw what the theme asks for, below the stack
on_software = true     # false: no shaders of several passes where there is no GPU
budget_ms = 0.0        # ask about a shader that takes more GPU time a frame than this...
budget_frames = 90     # ...for so many frames in a row; 0 asks only when frames come late

# Drawn in this order, panes before the window.
# A stack kept in the Appearance panel is drawn instead of this one and the theme's.
[[bterm.shaders.stack]]
shader = "crt"                     # a name, PLUGIN-ID/NAME, or a path starting with ./, ~/ or /
target = "window"                  # see below
preset = "amber"                   # one of the shader's own
params = { curvature = 0.05 }      # over the preset
animation = { mode = "on-change" } # over the shader's own

# For a shader wherever it is used, below what the stack says.
[bterm.shaders.shader.crt]
params = { noise = 0.0 }

# Stacks to switch to: `bmux shaders preset load late`.
[bterm.shaders.presets.late]
stack = [{ shader = "vignette" }]

# How every shader moves, below what is said for single ones.
[bterm.shaders.animation]
battery_fps = 0.0
```

Targets are `window`, `all-panes` (each one by itself), `focused-pane`, `unfocused-panes` and `pane:NAME`. A
shader that is written for only one kind says so.

A project's local configuration cannot choose shaders: they are programs that run on your GPU.

### Keys

Bind the commands as any plugin's:

```toml
[keybindings.runtime] # after the prefix key
s = "plugin:bmux.shaders:panel"

[keybindings.global] # at any time
"ctrl+shift+r" = "plugin:bmux.shaders:toggle crt"
"ctrl+shift+n" = "plugin:bmux.shaders:preset-next"
```

### Themes

A theme can ask for shaders; the bundled `retro` theme does. Windows that draw none ignore it.

```toml
[[plugins."bmux.shaders".stack]]
shader = "crt"
preset = "amber"
```

## Movement, battery and safety

A shader is drawn when the content changes. Whether it also moves by itself is its `mode`:

- `static`: never.
- `on-change`: for `settle_ms` after output, a key, the cursor or focus changes. Then it is still,
  and an idle window draws nothing.
- `animated`: always, at `fps` (0 is the display's rate), or until nothing happened for
  `settle_after_idle_ms`.

A window that nobody can see stands still. So does one without focus (`pause_unfocused`), and one
on a system set to less motion (`reduce_motion`). On battery, shaders move at `battery_fps`.
What is fading when a shader comes to rest, such as the afterglow of a monitor, still fades to its end:
for `fade_ms` after the last change, only that goes on.

Light that flickers more than three times a second can cause seizures. The shaders here stay below
`max_flicker_hz`, which is 3; raise it only if you know that it is safe for you. A shader from
elsewhere may not keep to it.

## Your own shaders

Put them in `~/.config/bmux/shaders`, next to `bmux.toml` (`BMUX_SHADERS_DIR` names another
directory). bterm notices changes as you save. If the new version is broken, the last good one stays, a message tells you, and `bmux shaders status` shows the error with its file and line. `bmux shaders check FILE` checks one without a window. `[bterm.shaders]` is taken over the same way when you save `bterm.toml`.

A bmux plugin can ship shaders in a directory `shaders` beside its `plugin.toml`, in the directories
where bmux looks for plugins (`plugins.search_paths` and `<data directory>/plugins`). A name means
your own shader first, then the one built in, then a plugin's (of two plugins, the first by id).
Any plugin's shader can also be named with its plugin, as in `example.pack/crt`, and
`bmux shaders list` shows it so where the name alone means another one:

```bmux-cli
bmux shaders use example.pack/crt amber
bmux shaders set example.pack/crt.curvature=0.12
```

In `bterm.toml`, settings for one such shader need quotes: `[bterm.shaders.shader."example.pack/crt"]`.
A file of yours at that path in your shader directory comes first. Put a name with a space in quotes, as in
`bmux shaders use "example.pack/My look" amber` or `plugin:bmux.shaders:toggle "My look"`.

### Shader packs

Shaders can be installed and updated like plugins, from the marketplace (Ctrl+Alt+P) or with
`bmux plugin install ID`. bterm lists the shaders of the installed version in `bmux shaders list` and
the panel, as `plugin ID`, and notices a new version, going back to the one before and removing it
without a restart. A pack runs no program code on the machine; its shaders run on the graphics
processor, like any.

The shaders have to be on the machine with the window. When bmux runs on another one, the marketplace
screen installs the pack on both; see [Installing Plugins](plugin-ops.md#installing-plugins).

To make one, put your shaders in a folder `shaders` with a `plugin.toml` beside it, and publish it in a
[repository](plugin-ops.md#repositories). `examples/shader-pack` is a small one to copy. Each shader
is checked before anything is written. A pack can have [themes](plugin-ops.md#themes-in-packages) that
use its shaders, too. You are told when one has the name of a built-in shader, since
people then have to use its full name.

### A Ghostty or Shadertoy shader

Save it as `NAME.glsl` and use `NAME`. It defines

```glsl
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    fragColor = texture(iChannel0, uv);
}
```

`iChannel0` is the terminal. As in Ghostty, y grows downwards and the cursor's position is its
bottom left corner. A file without a description that reads `iTime` moves all the time, and one that
also reads when the cursor moved moves only after that; `animation` in the configuration changes it.

### WGSL

A `NAME.wgsl` file starts with its description and defines `effect`:

```wgsl
//! [shader]
//! name = "tint"
//! description = "Lays a colour over the window"
//!
//! [[parameter]]
//! name = "color"
//! type = "color"
//! default = "#ffb000"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 0.2
//!
//! [[pass]]
//! source = "tint.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    return vec4<f32>(mix(color.rgb, params.color.rgb, params.strength), color.a);
}
```

Colours are sRGB values, premultiplied in layers. `fx_to_linear` and `fx_to_srgb` convert them where
you add up light.

A directory with a `shader.toml` of the same content can have several passes, images and presets.

### The description

`[shader]` has `name`, `version`, `description`, `author`, `license` and `targets`
(`["window", "pane"]`).

`[[parameter]]` is something to turn. `type` is `float`, `int`, `bool`, `color`, `vec2`,
`vec3`, `vec4` or `enum`, with a `default` and, where they apply, `min`, `max`, `step` and `choices`. `label`, `about`, `group`
and `unit` are for the panel. Shaders read `params.NAME`.

`[[pass]]` draws once over the target or into a texture. A single file that names none draws itself
once over the target:

| Key                         | Meaning                                                                      |
| --------------------------- | ---------------------------------------------------------------------------- |
| `source`                    | The `.wgsl` or `.glsl` file                                                  |
| `name`, `output`            | What later passes read it as; the last pass draws the picture                |
| `inputs`                    | What it reads: layers, passes, feedback, assets. `["composition"]` if absent |
| `scale`, `size`, `per_cell` | Its size: of the target, in pixels, or in pixels for each cell               |
| `format`                    | `rgba8`, or `rgba16f` for light above 1                                      |
| `reach`                     | How many pixels away it reads. Lets small changes redraw only a part         |
| `when`                      | Parameters that must not be 0 or off for it to run (`!name`: that must be)   |

A pass that does not run costs nothing: whoever reads it gets its first input.

An input is a name or `{ from, as, filter, address, mipmaps }`. The layers are `composition` (all of
the picture), `background`, `text`, `cursor`, `selection`, `images` and `decorations`. A layer is
drawn only while a shader reads it.

`[[feedback]]` is a texture that keeps what the shader wrote in the frame before: reading it gives
the last frame's, writing it is a pass's `output`.

`[[asset]]` is a PNG (`path`) or noise (`noise = SIDE`, `seed`).

`[[warp]]` says how the shader moves the picture, so that the pointer follows: `barrel`,
`pincushion`, `scale-offset`, `jitter`. Their numbers can be parameters. Call `fx_warp(uv)` to do the
same in the shader.

`[animation]` is described above. `[reduced]` has parameters for systems set to less motion.
`[presets.NAME]` has `about`, `values` and `animation`.

### Moving without drawing everything again

bterm keeps what a pass drew for as long as nothing it reads changes: its inputs, the parameters and
the `frame` fields it uses. A shader that moves is cheap when only its last pass does. Put what
stands still into passes before it that read neither `time` nor `frame`, and let the last one draw
over the result. The monitor `crt` is made this way: `glass.wgsl` draws the tube, and `air.wgsl`
adds noise, flicker and what shakes.

These keys of a `[[pass]]` say more about when and where it draws:

| Key         | Meaning                                                                                      |
| ----------- | -------------------------------------------------------------------------------------------- |
| `warped`    | It reads what `fx_warp` has at a pixel, not the pixel itself; `reach` counts from there      |
| `settle_ms` | For a pass that writes feedback: how long after its last new input its result still changes |
| `every_ms`  | For a pass that writes feedback: it runs at most this often, for averages over a long time   |

Without `settle_ms`, a pass that writes feedback is drawn in every frame that moves, and so is
whatever reads it. With it, the pass rests once it has settled, and `reach` limits it to the parts
that still change. A pass with `every_ms` gets the time since it last ran as `time_delta`; what it
wrote reaches the picture in strips over the next frames, so that no single frame is slow.

Both take milliseconds, the name of a parameter that has them, or a multiple of one:
`settle_ms = { parameter = "persistence", times = 3.0 }`. A time that is too short leaves traces
standing, so rather give too much.

`when = ["noise|flicker"]` lets a pass run while either parameter is on. The last pass can have a
`when`, too, if its first input is a pass of the target's size and format: that one draws the picture
while the last one rests.

### What a shader knows

`frame.NAME` in WGSL, the other name in GLSL. Positions are pixels of the target.

<!-- uniforms:begin -->

| `frame.`                | GLSL                   | WGSL type             |                                                                                                                                                 |
| ----------------------- | ---------------------- | --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `resolution`            | `iResolution`          | `vec3<f32>`           | Size of the texture this pass draws, and 1.                                                                                                     |
| `time`                  | `iTime`                | `f32`                 | Seconds since the window's shaders started. Goes back to 0 after some hours, when nothing is moving.                                            |
| `time_delta`            | `iTimeDelta`           | `f32`                 | Seconds since the frame before.                                                                                                                 |
| `frame_rate`            | `iFrameRate`           | `f32`                 | Frames per second the shader is drawn at while it moves.                                                                                        |
| `frame`                 | `iFrame`               | `i32`                 | Frames drawn since the shader started.                                                                                                          |
| `sample_rate`           | `iSampleRate`          | `f32`                 | Always 44100; there is no sound.                                                                                                                |
| `channel_time`          | `iChannelTime`         | `vec4<f32>`           | `time` of each channel.                                                                                                                         |
| `channel_resolution`    | `iChannelResolution`   | `array<vec3<f32>, 4>` | Size of each of the first four inputs, and 1.                                                                                                   |
| `mouse`                 | `iMouse`               | `vec4<f32>`           | Pointer position while its main button is down (xy), and where it was pressed (zw, negative once released), as on Shadertoy.                    |
| `date`                  | `iDate`                | `vec4<f32>`           | Year, month from 0, day, and seconds since midnight, in local time.                                                                             |
| `cursor`                | `iCurrentCursor`       | `vec4<f32>`           | The cursor: left and bottom edge (xy), width and height (zw). The bottom edge is Ghostty's convention; `fx_cursor()` gives the top left corner. |
| `previous_cursor`       | `iPreviousCursor`      | `vec4<f32>`           | The cursor before its last change, like `cursor`.                                                                                               |
| `cursor_color`          | `iCurrentCursorColor`  | `vec4<f32>`           | The cursor's colour.                                                                                                                            |
| `previous_cursor_color` | `iPreviousCursorColor` | `vec4<f32>`           | The cursor's colour before its last change.                                                                                                     |
| `cursor_style`          | `iCurrentCursorStyle`  | `i32`                 | 0 block, 1 hollow block, 2 bar, 3 underline.                                                                                                    |
| `previous_cursor_style` | `iPreviousCursorStyle` | `i32`                 | The cursor's style before its last change.                                                                                                      |
| `cursor_visible`        | `iCursorVisible`       | `i32`                 | 1 while the program shows the cursor, whether or not it is blinked off.                                                                         |
| `cursor_change_time`    | `iTimeCursorChange`    | `f32`                 | When the cursor last moved or changed shape or colour.                                                                                          |
| `focus_time`            | `iTimeFocus`           | `f32`                 | When the target was last given focus.                                                                                                           |
| `unfocus_time`          | `iTimeUnfocus`         | `f32`                 | When the target last lost focus.                                                                                                                |
| `focus`                 | `iFocus`               | `i32`                 | 1 while the target has focus: the window, and for a pane also the pane.                                                                         |
| `cursor_blink`          | `iCursorBlink`         | `i32`                 | 1 while the cursor's blinking shows it.                                                                                                         |
| `window_focus`          | `iWindowFocus`         | `i32`                 | 1 while the window has focus.                                                                                                                   |
| `target_size`           | `iTargetSize`          | `vec2<f32>`           | Size of the whole target; differs from `resolution` in a pass with its own scale.                                                               |
| `target_origin`         | `iTargetOrigin`        | `vec2<f32>`           | The target's top left corner in the window.                                                                                                     |
| `window_size`           | `iWindowSize`          | `vec2<f32>`           | Size of the window.                                                                                                                             |
| `cell_size`             | `iCellSize`            | `vec2<f32>`           | Size of a character cell.                                                                                                                       |
| `grid_size`             | `iGridSize`            | `vec2<f32>`           | Columns and rows of the target.                                                                                                                 |
| `pointer`               | `iPointer`             | `vec2<f32>`           | Pointer position, wherever the buttons are.                                                                                                     |
| `selection`             | `iSelection`           | `vec4<f32>`           | The selection's bounds: left, top, width, height; all 0 without one.                                                                            |
| `buttons`               | `iButtons`             | `i32`                 | Buttons held: 1 main, 2 secondary, 4 middle, added up.                                                                                          |
| `scale_factor`          | `iScaleFactor`         | `f32`                 | Physical pixels per logical pixel.                                                                                                              |
| `key_time`              | `iTimeKey`             | `f32`                 | When a key was last pressed.                                                                                                                    |
| `output_time`           | `iTimeOutput`          | `f32`                 | When a program last changed the target's content.                                                                                               |
| `bell_time`             | `iTimeBell`            | `f32`                 | When the bell last rang.                                                                                                                        |
| `flicker_limit`         | `iFlickerLimit`        | `f32`                 | How fast light may flicker, in Hz. `fx_flicker` keeps to it.                                                                                    |
| `reduce_motion`         | `iReduceMotion`        | `i32`                 | 1 when the user asks for less motion.                                                                                                           |
| `animating`             | `iAnimating`           | `i32`                 | 1 while the shader is moving; 0 in the still frame it settles on.                                                                               |

| `theme.`               | GLSL                        | WGSL type               |                                                                               |
| ---------------------- | --------------------------- | ----------------------- | ----------------------------------------------------------------------------- |
| `palette`              | `iPalette`                  | `array<vec3<f32>, 256>` | The 256 colours programs choose from by number; the first 16 are the theme's. |
| `background`           | `iBackgroundColor`          | `vec3<f32>`             | Default background.                                                           |
| `foreground`           | `iForegroundColor`          | `vec3<f32>`             | Default text colour.                                                          |
| `cursor_background`    | `iCursorColor`              | `vec3<f32>`             | The theme's cursor colour.                                                    |
| `cursor_text`          | `iCursorText`               | `vec3<f32>`             | Text under a block cursor.                                                    |
| `selection_foreground` | `iSelectionForegroundColor` | `vec3<f32>`             | Selected text.                                                                |
| `selection_background` | `iSelectionBackgroundColor` | `vec3<f32>`             | Behind selected text.                                                         |
| `accent`               | `iAccentColor`              | `vec3<f32>`             | The theme's accent colour.                                                    |

<!-- uniforms:end -->

### Functions

WGSL shaders can call `fx_hash`, `fx_noise`, `fx_to_linear`, `fx_to_srgb`, `fx_luma`,
`fx_since(time)`, `fx_cursor()`, `fx_previous_cursor()`, `fx_flicker(rate)`, `fx_inside(uv)`,
`fx_rectangle(point, middle, half_size)` and `fx_warp(uv)`.
[`library.wgsl`](../packages/render-shaders/src/library.wgsl) describes them.

### Limits

A shader is checked before the GPU sees it: at most 24 passes, 8 inputs for a pass, 4 feedback
textures, 128 parameters, textures up to 4096 pixels a side, and bounded source size and nesting. A
loop that never ends cannot be told in advance: if a shader hangs the GPU, bterm starts its renderer
again and leaves that shader off.

## When something is wrong

- **Nothing changes.** `bmux shaders status` says whether the shader is off, and why: an error, or a
  graphics driver that failed.
- **It is slow.** bterm never switches a slow shader off by itself. When most frames have come late
  for about ten seconds, it asks, and changes nothing until you choose:
  - *Make it lighter* draws half as many frames and softer glow. Text stays as sharp as it is.
  - *Keep it as it is* does not ask about it again.
  - *Turn it off* leaves it off until you choose it again, or `bmux shaders enable NAME`.

  The answer holds for that look on that screen size and graphics chip. A window without the tab bar
  has nobody to ask, and draws on.

  `bmux shaders bench crt amber` measures how long this machine's GPU takes, still, while typing and
  while scrolling; `--size 3840x2160` picks the size and `--passes` tells the passes apart.
- **The graphics driver failed.** The shader it failed over is left off, and a notice offers to try
  it again; so does `bmux shaders enable NAME`.
- **Text is hard to read.** `crt` with `subtle` changes the least. Turn `curvature` and
  `raster_strength` down first.
- **The fan runs.** Set `animation = { mode = "on-change" }`.
