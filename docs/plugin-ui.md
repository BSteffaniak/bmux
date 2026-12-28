# Writing plugin UIs

`bmux_plugin_ui` is how a plugin draws attach UI: a sidebar, a bar, a panel, a
menu, a toast. You write a `view` of your state and an `update` for your
messages. The runtime publishes the surfaces, keeps their identities and
revisions, sends only what changed, routes input to the element it lands on,
and has the host paint hover, press and focus. Your view's text is copyable.

The tab bar (`plugins/tab-bar-plugin/src/ui.rs`) is a complete worked example:
a strip, a context menu, toasts, an inline editor and drag to reorder.

Underneath is the surface contract described in [plugins.md](plugins.md)
(`PluginSurface`, `RenderOp`, host-resolved placement). You can still publish
surfaces yourself; the runtime is the easy path, not the only one.

## A UI in thirty lines

```rust
use bmux_plugin::RenderStyle;
use bmux_plugin_ui::{Effects, Element, Length, PluginUi, ViewCx};

struct Counter {
    clicks: u32,
}

#[derive(Clone)]
enum Msg {
    Increment,
    Reset,
}

impl PluginUi for Counter {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        Element::column(vec![
            Element::text(format!(" clicked {} times", self.clicks), RenderStyle::new().bold()),
            Element::text(" reset ", RenderStyle::new().reverse())
                .on_click(Msg::Reset)
                .tooltip("start counting again"),
        ])
        .width(Length::Cells(cx.width))
        .on_click(Msg::Increment)
    }

    fn update(&mut self, msg: Msg, _fx: &mut Effects) {
        match msg {
            Msg::Increment => self.clicks += 1,
            Msg::Reset => self.clicks = 0,
        }
    }
}
```

`view` must depend only on the state (and `cx`): the runtime calls it when the
state may have changed and compares the result with what it published.

## Showing it

In an attach client (bundled plugins and frontend dynamic libraries), mount
the UI into the presentation's resources:

```rust
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin_ui::{Mount, MountedUi};

let layout = PluginLayoutId::new("example.counter", "panel");
let ui = MountedUi::mount(
    resources,
    Counter { clicks: 0 },
    Mount::new("example.counter", "panel", PluginSurfaceTarget::Layout(layout.clone())),
    Some(PluginLayoutRequest::split(layout, 0, LayoutEdge::Right, LayoutExtent::Cells(24))),
);
```

The surface follows its layout allocation: `ViewCx` is the space the host
gave it (`width`, `height` and where it is, `x`, `y`). Dropping the
`MountedUi` takes the UI, its layout and its input down.

To change the UI from your own tasks (data arriving on the event bus, a
timer), use a `UiHandle`:

```rust
let handle = ui.handle();
handle.update(|counter| counter.clicks = remote_count);
handle.update_if(|state| state.tick()); // draws only when `tick` returns true
let shown = handle.read(|counter| counter.clicks);
```

Commands and service answers the host routes to your plugin go through
`handle.input(msg)`, which runs the message and returns what the host should
do (`AttachInputResult`).

Out of the attach client (a process plugin, a backend dynamic library),
`PublishedUi` runs the same `PluginUi` and gives you the whole presentation to
publish on your `<plugin id>/presentation` state channel, as JSON. Input on its
regions arrives as `handle-input` on your provider of the attach input
contract (`bmux_attach_input_protocol`, a `@provider-scoped` BPDL interface
your world provides under your own capability; name it in the mount with
`bmux_attach_input_protocol::endpoint(capability)`); convert the event to an
`AttachInputEvent`, pass it to `PublishedUi::input` and publish what it
returns. That channel keeps only the latest value, so every publication is the
whole UI; attach clients compare it and repaint only what changed. The
presentation names the UI's input endpoint, and attach clients send it the
space they allocate its layout as an `allocation` input event, which
`PublishedUi::input` applies: the UI is drawn at the size it is given.
`examples/presentation-plugin` is a step-by-step tutorial of the whole loop.

### Streaming from outside the attach client

`StreamedUi` is `PublishedUi`'s twin for plugins that publish a presentation
stream (`<plugin id>/presentation-stream`, declared `stream` in the manifest or
`publish "..." stream forward;` in BPDL). It returns encoded frames: the whole
UI from `snapshot()`, then only what changed from `update`, `input` and
`resize`. Attach clients apply them in order; one that joins, or misses a
frame, asks for a snapshot on `<stream>/resync`, which reaches the plugin as an
event: answer it with `resync(payload)`, passing the event's bytes (the client's
hello). `snapshot()` still answers, for clients that never draw pictures.
Process plugins run long with
`process_persistent_worker = true` and may publish at any time.

### Described UIs: other languages

A plugin that does not link this crate describes its UI as data instead:
`bmux_plugin_ui::described` defines a `Description`, published on a
`<plugin id>/ui` stream: every surface the plugin shows, each a name, an
optional layout request and a tree of `Node`s. Nodes name the elements of the
table below (all of them but `lazy` and `live`, which only matter to code
running in the attach client) with their sizes, padding, background, host-
painted hover/pressed/focused styles, tooltip, pointer shape, role and caret.
Attach clients run each surface as a `DescribedUi`, a `PluginUi`, so the
element set, layout, painting, diffing and hit-testing are this crate's
alone; a language's SDK builds nodes and handles what comes back.

- A node with an `id` lists the `Handler`s it wants (click, activate, double
  and right click, keys, scroll, paste, focus lost, every pointer event).
  They fire as `Fired { surface, input }` frames on `<plugin id>/ui/input`,
  delivered to the plugin as events carrying the frame's bytes; embeds laid
  out at a new size fire `EmbedResized`.
- A surface without a layout shows only its layers: a plugin can show just a
  popup, a modal dialog or toasts. A layer attaches to elements of its own
  surface.
- A virtual list carries the rows from its offset that the plugin built
  (enough to fill the space shown), so a long list costs what is visible.
- A client that starts following asks for the description on
  `<plugin id>/ui/resync`.

`packages/plugin-ui-python` (`bmux_ui`) is the Python SDK: `view()` and
`update(msg)` (or `surfaces()` for more than one surface), served by
`run(app, layout=split("right", 22))`. `examples/process-plugin-python-ui`
is a complete plugin.

### Projected pictures

A component that draws a picture through a projection (a plane's thumbnails, a
card in perspective) is resampled into cells, which every presenter can show.
Paint it with `tui::component_for(cx, ..)` instead of `tui::component(..)` and
the same cells are published, plus, for hosts whose presenters draw pictures
themselves (bterm's window, a browser), an `Element::picture` over them: the
host draws the picture at pixel resolution there. Hosts negotiate it: a
stream's clients say what they draw in their resync hello (again whenever
that changes), and the stream carries pictures once one of them draws them,
as long as no client without a hello (version 1) has asked; clients whose
presenters draw only cells skip them. Each picture's cells go once; a pan
sends only where it is drawn. Pictures past a surface's or the stream's
bounds stay cells. Retained state (`PublishedUi`) and
described UIs stay cells only. The design is "Pictures across process
boundaries" in `docs/development/plane-foundation-plan.md`.

## Elements and layout

| Element                                                   | What it is                                                                |
| --------------------------------------------------------- | ------------------------------------------------------------------------- |
| `Element::text(text, style)`                              | One line in one style                                                     |
| `Element::spans(spans)`                                   | One line of differently styled spans                                      |
| `Element::row(children)`, `column`, `stack`               | Children left to right, top to bottom, or over each other                 |
| `Element::place(vec![(rect, child)])`                     | Children at fixed cells, for layouts computed elsewhere                   |
| `Element::canvas(ops)`                                    | Custom drawing with `RenderOp`s, in the element's own cells               |
| `Element::embed(content)`                                 | A live terminal (a pane's content) in the element's cells (see Terminals) |
| `Element::picture(draw)`                                  | A projected picture a native presenter draws over the cells before it     |
| `Element::virtual_list(count, row_height, offset, build)` | A long list; only the rows in view are built                              |
| `Element::lazy(key, &deps, build)`                        | A subtree rebuilt only when `deps` change                                 |
| `Element::live(&handle)`                                  | Content a `LiveHandle` updates without running the view                   |
| `Element::layer(layer, child)`                            | Part of the view shown as its own surface (see Layers)                    |
| `bmux_plugin_ui::tui::component(..)`                      | A `bmux_tui` component, its regions and copyable text                     |
| `widgets::menu(..)`                                       | A bordered menu with keyboard keys (`MenuKey`)                            |

Sizes along an axis are `Length::Auto` (what the content needs),
`Length::Cells(n)` or `Length::Fill` (a share of what is left). `.padding`,
`.background(style)` and `.key(name)` (a stable identity among siblings, so a
reordered list republishes only what moved) apply to any element.

Colors can be theme tokens (`RenderColor::Token(ThemeToken::Accent)`): the host
resolves them, so a theme change needs no republish.

### Links and underlines

A style can draw its underline curly, dotted, dashed or double
(`.underline().underline_styled(RenderUnderline::Curly)`), in a color of its
own (`.underline_colored(color)`), and make its cells a hyperlink:

```rust
let mut links = RenderLinks::new();
let docs = links.insert("https://example.com/docs", None);
Element::text("docs", RenderStyle::new().underline().linked(docs)).links(links)
```

A style names its link by a key; the element carries where the links lead
(`Element::links`, `LiveHandle::set_linked`), so a link over many cells is sent
once. Give a link's parts the same `id` to join them over several rows. A
`bmux_tui` component in a view needs none of this: what it paints
with `PaintCx::link` and its underlines are published as they are.

A link leads to an `http`, `https`, `mailto` or `file` URI of at most 2083
bytes (its `id` 250) without control characters or ones that change the
direction of text. `insert` returns `None` for any other, and past 1024 links
in a surface. The host checks again, so a refused link's text shows unlinked.
A terminal without support for these gets a plain underline and no link, and so
does a host older than them. Interaction styles (hover and its like) can change
the underline, not the link.

## Input

Give an element handlers and it takes input over its cells:

- `.on_click(msg)`: a left press (`.on_double_click` for the second in a run;
  the host counts clicks). `.on_right_click(msg)` for menus.
- `.on_activate(msg)`: button semantics; the message is sent when a press on
  the element is released over it.
- `.on_pointer(|pointer| Option<Msg>)`: every pointer phase, typed. A press it
  takes captures the pointer, so the drag and the release come back to it, in
  the element's cells (`x`, `y`, which can leave it during a drag) and the
  surface's (`col`, `row`) and the terminal's (`screen_x`, `screen_y`), with the
  modifiers.
- `.on_scroll(|delta| msg)`: wheel steps.
- `.on_key(|key| Option<Msg>)`, `.on_paste(|text| msg)`, `.on_focus_lost(msg)`:
  keyboard focus is given on click. `.focusable()` takes focus without a key
  handler of its own, also for a click on what is in it, and `.focus_on_hover()` takes it on hover where the user
  has that configured.
- `.id(name)` names the element's region (otherwise its key path names it).

Keys no element takes, paste and focus loss reach the app's own hooks
(`PluginUi::key`, `paste`, `focus_lost`): that is where a menu or editor that
holds the keyboard reads them. `PluginUi::focus_changed` observes focus moving
on and off your regions.

`update` asks for anything beyond redrawing through `Effects`:

- `fx.invoke(invocation)`: call a service (switch a tab, rename it).
- `fx.capture_keyboard()`, `fx.release_capture()`: hold the keyboard while a
  menu or editor is open.
- `fx.pass_through()`: the input was seen but is not yours; it goes on to what
  is under the UI.
- `fx.status(text)`, `fx.preserve_focus()`, `fx.unchanged()` (skip drawing).

## Hover, press, focus and tooltips cost nothing

Declare how an element looks in each state and the host paints it, with no
round trip and no republish:

```rust
Element::text(" logs ", tab)
    .hover(StateStyle::swap(tab, hovered_tab))
    .pressed(StateStyle::all(RenderStylePatch { reverse: Some(true), ..Default::default() }))
    .tooltip("open the logs tab")
```

Hover is not delivered to your app unless the element asks with
`.on_pointer`.

## Layers: menus, popovers, toasts

A layer is part of the view shown as its own surface, placed by the host:

```rust
Element::layer(
    Layer::attached("menu", format!("tab:{id}"), Side::Below).layer(100).z(1).modal(true),
    widgets::menu("item", &labels, focused, 26, style, Msg::MenuItem),
)
```

`Layer::attached(key, region, side)` sits beside the element whose `id` is
`region` and follows it; `Layer::anchored(key, anchor)` sits in the space
layout leaves; `Layer::cover(key, cols, rows)` covers the terminal (a backdrop
that dismisses a menu on a click outside it). A layer is sized by its content
unless you give it `.size(w, h)`. Its key is its surface's id. Input on a modal
layer is always the UI's, used or not.

## Terminals

`Element::embed(content)` shows live terminal content in the element's cells:
the grid of `content`, a pane's id. The host composes it as it composes panes,
with its colors, cursor, wide characters and graphics, as output arrives; the
UI publishes nothing for it, so a busy terminal costs what a pane costs.

```rust
Element::column(vec![
    Element::text(" build", RenderStyle::new().reverse()),
    Element::embed(self.build_pane).height(Length::Fill),
])
```

- The content keeps its own size. A terminal the plugin runs itself is a
  program session (`pane-runtime-execution-v4/new-program-session`, a terminal
  outside any layout): start it at the size of the cells it is shown in, and
  resize it (`pane-runtime-execution-v4/resize`) when they change:
  `PluginUi::embed_resized` returns a message whenever an embed is laid out at
  a new size.
- Content the layout already shows is not shown again: its size belongs to
  the layout.
- `.interactive()` makes an embed take input: a click focuses it and keys,
  paste and the pointer then reach its program as they reach a focused pane.
  Its owner opts the terminal in (`pane-runtime-shared-input-v1/share-input`
  with its execution token); then any client attached with write permission
  may type into it. Otherwise an embed takes no input.

`examples/terminal-panel-plugin` runs `top` in a panel this way.

`Element::terminal(content)` shows a terminal the plugin drives itself, with
no program session: the plugin publishes what its program would write to a
tty on its `<plugin id>/terminal-output` stream (declared `stream`), as
`bmux_plugin_ui::terminal_output(content, bytes)` frames, and each attach
client emulates it locally, as it emulates panes, sized to the element. A
client that starts showing it asks for the screen on
`<plugin id>/terminal-output/resync`: redraw it whole. With `.interactive()`,
the keys typed into it come back as `TerminalBytes` frames on
`<plugin id>/terminal-output/input`, delivered to the plugin as events.

## Editors and the terminal cursor

`.caret(x, y)` shows the real terminal cursor at a cell of the element while
the UI has focus. The tab bar's rename editor uses `bmux_tui_components`'
text input for editing and `caret` for the cursor.

## Fast UIs

- The runtime diffs by key: give list items and anything that moves a `.key`.
- `lazy` skips rebuilding a subtree whose inputs did not change.
- `virtual_list` builds only the visible rows of any number.
- `live` handles update content many times a second (`handle.set(ops)`, then
  `MountedUi::flush_live`) without running the view.
- Hover and press styles are the host's: never republish to show them.
- Ticks that may change nothing: `UiHandle::update_if`.

## Testing

`UiRuntime` runs a UI without any host: `resize`, `input(&event)`, `paste`,
`focus_lost` and `send` return the change sets the host would receive, which
you can apply to a `PluginSurfaceRegistry` and inspect. `MountedUi` mounts on
a `PresentationScope`: in a plugin, the scope of the presentation an
attachment keeps (`KeptPresentation::scope`); in a test,
`AttachPresentationResources::isolated(..).scope()`, or a presentation shown
on those resources with `bmux_attach_input_protocol::kept::in_process`, so a
test can dispatch input through `resources.input` exactly as an attach client
does. See the tests in `packages/plugin-ui/src/tests.rs` and the tab bar's.
