# bmux_tui_components

Reusable, opt-in terminal UI components built on BMUX's measurable component,
scoped-paint, and interaction primitives.

The crate keeps caller-owned state separate from reusable policy. Components
resolve an authoritative `LayoutNode` through `Component::layout`, paint that
exact layout through `PaintCx`, and route events through `EventCx`. Applications
should not assign raw frame areas to reusable controls or reconstruct component
geometry after painting.

## Pointer presentation

Controls publish hit roles through their ordinary scoped paint path. The shared
`bmux_tui::pointer` resolver maps those roles to automatic pointer intent using
the committed scene: buttons use `HitRole::Action`, while editable text uses
`HitRole::TextInput`. Keep disabled state in the control's caller-owned state;
disabled regions must not advertise an actionable override or expose lower
controls through their geometry.

Custom controls may set `bmux_tui::hit::HitRegion::pointer_intent` when a role
default is insufficient. Use `PointerIntent::Auto` to return to role-derived
behavior rather
than maintaining a separate hover-to-shape table. Explicit shape or hidden
intent
remains explicit during capture. Use the existing interaction router's capture
and modal scope, not independent control-local terminal state. Modal
presentation
must publish the appropriate scoped hit geometry and exclude background input.

Components do not write OSC 22, hide the text caret, or own terminal cleanup.
The runtime's [pointer controls example](../tui-runtime/examples/pointer_controls.rs)
combines real `ButtonComponent`, `TextInputComponent`, and `ModalFrameComponent`
controls with a custom drag handle through the standard presenters and a single
committed interaction router. Its [run instructions](../tui-runtime/README.md#interactive-pointer-controls)
cover overrides, modal exclusion, capture, and explicit restoration.

`Hidden` is a host-dependent pointer intent, not a portable OSC 22 value. Pass
resolved intent through the terminal backend only when its output API supports
it; component availability alone makes no claim about the host terminal.

## Cargo features

The crate has no default component set. Enable only the controls an application
uses:

```toml
bmux_tui_components = { version = "0.0.1-alpha.1", default-features = false, features = [
    "dialog",
    "selectable-list",
    "text-input-box",
] }
```

Each public component has an additive feature of the same kebab-case name. A
composed component
activates its implementation prerequisites, so enabling `dialog` also enables
its modal frame,
action row, and button. Consumers do not need to repeat those internal
dependencies.

Optional bundles provide ergonomic groups: `forms`, `navigation`,
`data-display`, `overlays`, and
`text-editing`. The `all` feature enables every component for galleries,
documentation, and broad
validation; it is intentionally not a default production choice.

Cargo unifies features across the dependency graph. Features therefore only add
APIs and optional
dependencies; runtime policies control whether an enabled component accepts
keyboard or mouse
input. Display-only components do not activate BMUX text editing or Unicode
grapheme editing.
The repository verifies the no-feature, individual-feature, bundle, and
all-feature matrix with
`scripts/check-tui-component-features.sh`.

The component theme separates application canvas from normal, raised, and
overlay surfaces. Semantic
role styles are deterministically patched over the selected surface: an explicit
role foreground,
background, or modifier wins, while omitted values inherit from that surface.
Overlay themes may
also carry a scrim. `terminal_default()` preserves `Color::Default` at every
depth; `opaque_dark()`
and `opaque_light()` provide neutral gallery/reference palettes rather than
product theme policy.

## Split buttons

`split_button::SplitButton` (feature `split-button`) pairs a primary action
with a `▾` toggle that opens an anchored menu of alternatives, such as a
"Copy as CSV" action with other formats in its menu. It is immediate-mode like
`Button` and `Menu`. The caller owns `SplitButtonState`, routes events through
`handle_event(area, bounds, …)`, paints the buttons with `paint`, and paints
the
popup last with `paint_menu`. The popup occludes what lies beneath it and opens
below the control, or above when there is no room, right-aligned and kept within
`bounds`. Outcomes are `Primary`, `Selected { index, id }`, `Opened`, `Closed`,
or redraw states. A click outside or Escape closes the menu, and `alt+↓` opens
it from a focused button. `split_button::choice(id, label, checked)` builds
check-marked items for mutually exclusive choices.

## Date pickers

`date_picker::DatePicker` (feature `date-picker`) edits a `chrono` date,
date-time, or time (`DatePickerMode::{Date, DateTime, Time}`), with optional
seconds and a Monday or Sunday week start. It renders a `‹ November 2026 ›`
header, a weekday row, a six-week grid (outside days dimmed, today marked, the
selection highlighted), and an `HH : MM : SS` row. The caller owns
`DatePickerState`, including the "today" reference passed to
`DatePickerState::with_today`; painting never reads the clock.
`DatePicker::preferred_size` returns the natural size for anchoring the picker
as a popup with `Rect::popup`.

Arrows move by day/week, PageUp/PageDown by month (with Shift, by year),
Home/End jump to the month's ends, and `t` jumps to today. Tab/Shift+Tab move
between the calendar and the time fields, where Up/Down wrap and digits type
values. Clicking a day selects it, double-clicking submits, the arrows and the
wheel over the calendar change the viewed month, and the wheel over a time
field changes it. Outcomes are `Changed(value)`, `Submitted(value)` (Enter or
double-click), `Cancelled` (Escape), `Redraw`, or `Ignored`.

`DatePickerPolicy::interactive()` is that compact picker.
`DatePickerPolicy::full()` adds a text field above the calendar that parses
as you type (`2026-11-04 14:30`, `2026-11-04T14:30:05`, `14:30`, and `now`,
`today`, `yesterday` or `tomorrow`, optionally followed by a time) and moves
the calendar and time with it. A line under the field shows the value readably
("We 4 Nov 2026, 14:30:05"), or why the text is not a value yet. The full
picker also adds `«` / `»` year arrows, a month grid (click the title or press
`m`), ▲ / ▼ buttons on each time field, and Now, Today, Cancel and OK
buttons.
Each policy flag can also be enabled on its own. The full picker fills the
width it is given (`DatePicker::size_for_width`); from `SIDE_BY_SIDE_WIDTH`
columns a date-time picker puts the time, Now and Today beside the calendar
rather than under it. With `offsets`, the field
accepts a UTC offset (`+02:00`, `Z`) and `DatePickerState::offset` returns it.
Relative words and the Now and Today buttons use the clock the caller passes
to `DatePickerState::set_now`, so hosts choose the time zone. While typed text
is not a value, `DatePickerState::text_pending` is true, and the picker does
not submit it. `DatePicker::hints` lists the focused part's keys.

## Bordered panels

Use `pane::PaneComponent` with a `pane::Pane` configuration and a content child
such as `bmux_tui::composition::TextBlock`. Do not hand-paint borders or write
titles over full-width rows: row replacement clears unused cells and can erase
chrome. The pane owns title clipping, border/padding geometry, and the child's
clipped content area. Low-level `PaintCx` calls belong inside custom components.

```rust
use std::cell::Cell;
use bmux_tui::composition::TextBlock;
use bmux_tui::geometry::Rect;
use bmux_tui::text::TextWrap;
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};

let state = Cell::new(PaneState::new(Rect::new(0, 0, 40, 10)));
let logs = PaneComponent::new(
    "logs", // Stable application-owned identity, not a list index.
    Pane::new().title("Logs"),
    &state,
    TextBlock::new("Log content").wrap(TextWrap::None),
);
```

Enable the `pane` feature. Keep interactive pane state in the caller across
frames, and lay out, paint, and route events through the same component tree.
Applications remain responsible for sanitizing untrusted text and choosing
content wrapping/scrolling policies.

Title-row buttons (collapse, maximize, close, …) are `PaneTitleAction`s. They
are right-aligned on the top border, and each registers a hit region
`<pane id>.action.<action id>`. When the row is too narrow, the leftmost actions
are dropped first, then the title is clipped; widths are measured in cells.
`Pane::title_hit(true)` also registers the whole title row as `<pane id>.title`,
for focus or double-click handling (use `bmux_text_edit::pointer::ClickTracker`
to count clicks). `Pane::title_layout` returns the same geometry the pane
paints.

```rust
use bmux_tui_components::pane::{Pane, PaneTitleAction};

let chrome = Pane::new()
    .title("Files")
    .title_hit(true)
    .action(PaneTitleAction::new("collapse", "▾"))
    .action(PaneTitleAction::new("close", "✕"));
```

`Pane::action_group(group, actions)` appends actions drawn as one cluster:
`PaneTitleGroup` gives the `start` cap, the `separator` between members and the
`end` cap (`PaneTitleGroup::joined()` is `"┤ "`, `" "`, `" ├"`), with no border
between members. Unstyled pieces change only the border cells' symbols, so the
caps keep the border's colours and join its line; a group keeps one border cell
before
the corner. Members are ordinary actions with their own hit regions and drop
leftmost first; the caps stay while any member shows. Their geometry is
`PaneTitleLayout::groups`. `PaneTitleAction::hover_style` layers a style over
an action while `Pane::hovered_action(Some(id))` names it (hover is the
caller's state; it changes paint only, never geometry).

`Pane::right_title` writes non-interactive status (a count, a state) on the
title row, right-aligned before the actions. It is shown only when the whole
title fits beside it with a one-cell gap; otherwise it is dropped and the title
keeps the room. Its geometry is `PaneTitleLayout::right_title`.

`Pane::footer` writes text right-aligned on the bottom border, such as a count
or total that would compete with tabs and actions in the title row. It is
truncated with an ellipsis when the border is too short, and its geometry is
`Pane::footer_area`.

A title can also be a component: `PaneComponent::title_content` takes, for
example, a `Row` holding a label and a `tab_bar::TabBarComponent`. The pane
measures it and places it where a text title would go (after the actions take
their room, clipped to what remains), paints it there, and routes events to it,
so each tab's own hit region (`<tab bar id>.<tab id>`) works inside the title
row
and tabs clipped away register nothing. The whole-row `<pane id>.title` region
sits beneath the tabs.

A pane can carry the scrollbar of a viewport inside its content on its right
border: `PaneComponent::border_scrollbar(viewport, source)` takes the
viewport's layout id (`selectable_list::list_viewport_id` for a list) and a
`scroll_view::ScrollSource` holding its scroll state (a `Cell` of
`ScrollViewState` or of `SelectableListState`). It takes no content width,
appears only while the content overflows, and can be dragged or clicked through
its `<pane id>.scrollbar` region. Its geometry is
`Pane::border_scrollbar_track`, and `scroll_view::TrackScrollbar` paints and
drives the same kind of scrollbar on any other track.

## Resizable panel groups

`panel_group::PanelGroupComponent` lays out children along one axis with fixed
(`PanelSize::fixed`) or weighted (`PanelSize::flex`) sizes, per-panel min/max
constraints, and draggable dividers. State (`PanelGroupState`) is caller-owned:
keep it across frames and persist `sizes()` if layouts should be remembered.

* **Divider modes.** `PanelDividerMode::Gap` reserves a one-cell divider line
  between panels. `PanelDividerMode::Overlay { before, after }` takes no space:
  the handle covers the adjacent panels' own edge cells (typically their
  borders) and is highlighted in place, keeping their symbols, while hovered or
  dragged. For stacked bordered panes, `Overlay { before: 1, after: 0 }` keeps
  the lower pane's title row free for its own clicks; side by side,
  `Overlay { before: 0, after: 1 }` keeps the left pane's right border free for
  a border scrollbar.
* **Flexible resizing.** With `PanelGroupResizePolicy::preserving_flex(true)`,
  resizing rebases flex weights to the current cell lengths, so the resized
  proportions survive later area changes; otherwise resized panels become fixed.
* **Programmatic resizing.** `PanelGroup::resize_divider` moves a divider by a
  number of cells (for keyboard resizing) with the same constraint clamping as
  dragging.
* **Collapsing.** `PanelGroupState::collapse(index, cells)` shrinks a panel to a
  size that ignores its constraints and remembers the previous size;
  `expand(index)` restores it, and `set_size` on a collapsed panel changes what it
  restores to. Dividers next to a collapsed panel neither resize nor react to the
  pointer.

* **Maximizing.** `PanelGroupState::set_maximized(Some(index))` lays out only
  that panel, over the whole group: the others are not laid out, painted or
  routed events, and no divider shows or resizes, until `set_maximized(None)`.
  `PanelGroup::layout` reports the hidden panels and dividers as empty
  rectangles. For nested groups, maximize the branch holding the panel in each
  group along the way.

* **Outcomes.** `PanelGroupComponent` records what each event did (divider drags
  starting and ending, resizes, focus) in its state: `drain_outcomes()` returns
  them, for example to save sizes when a drag ends.
* **Keyboard resizing.** `PanelGroupPolicy::interactive().with_keyboard_resize(step)`
  lets `ctrl+←`/`ctrl+→` (or `ctrl+↑`/`ctrl+↓` stacked) move the focused panel's
  divider by `step` cells. `PanelGroupState::set_focused_panel` focuses a panel.
* **Keyed children.** `keyed_child(key, child)` names a child's hit region
  `<id>.panel.<key>` instead of by its position.

Applications that route pointer input themselves can call
`PanelGroup::handle_event` with the group's area from the presented layout
(`EventCx::find_visible_rect` on the group's layout id).

## Panel layouts

`panel_layout` (feature `panel-layout`) gives applications panels that resize,
minimize, maximize, close, reorder, dock and stack out of the box, each
behaviour optional. It replaces hand-written glue between panel groups, window
controls and saved layouts.

* **Model.** `PanelLayout<K>` is a keyed tree built with `row`, `column`,
  `stack` (panels sharing a place behind tabs) and `panel`. Member sizes are
  cells, shares or weights (`Size::cells`, `Size::percent`, `Size::weight`);
  `fill()` names the member that takes leftover room, `keep_one_expanded()`
  keeps a group from minimizing everything. `PanelSpec` sets each panel's
  limits (minimum and maximum width and height) and what it allows (closable,
  minimizable, maximizable, movable, `stackable` behind tabs, `bare` without
  pane chrome, and whether closing hides it or only reports `CloseRequested`).
* **Window state.** Minimized panels collapse along their group's axis (a
  strip side by side, a title row stacked); the maximized panel is laid out
  alone; closed panels are hidden where they are and `reopen` brings them back
  with the same place and size. `set_present` / `retain_present` hide panels
  the application does not have right now without closing them. `reveal(k)`
  undoes whatever hides a panel and focuses it.
* **Width and height rules.** `PanelSpec::hide_below(cols)`,
  `hide_below_height(rows)` and `priority` hide panels when the area is
  narrow or short (lowest priority first, until the rest fit their
  minimums), `fallback(Fallback::Overlay)` lists such panels in
  `Arrangement::overlays` for the application to show as a modal or drawer,
  `Member::stack_below(cols)` stacks a side-by-side group when narrow (sized by
  `stacked_size`). `PanelSpec::auto_hide_below(cols)` is the soft form of
  `hide_below`: the panel hides when narrow unless the user showed it
  (`reveal`, `reopen`; `close` forgets that, `is_kept_shown` reports it, and
  `save()` keeps it). `PanelLayoutOptions::focus_only_below` (columns) and
  `focus_only_below_height` (rows) show one panel alone: the
  `PanelSpec::primary(true)` one, else the focused one; with
  `bare_when_alone` it is drawn without border or title
  (`Arrangement::bare`). A group's size follows its members' `max_width` /
  `max_height` when every member has one. `set_kept_shown(k, false)` lets
  `auto_hide_below` hide a panel the application revealed itself, without
  closing it.
* **Relocation.** `PanelLayout::relocate_below(k, cols, target)` (or
  `set_relocation(k, Some(Relocation::new(cols, target).size(size)))`) shows a
  panel at a `Target` while the area is narrower than `cols`, for example a
  side panel under the document with `Target::Edge { of: doc, side:
  Direction::Down }`. Rules are keyed by panels, so they survive the user
  rearranging the layout, and they are applied only when arranging: the
  user's tree stays what `root()` and `snapshot()` hold, and
  `Arrangement::relocated` lists the panels moved. A relocated panel keeps its
  own size there (`Relocation::size` until the user resizes it there, kept
  by `save()`); resizing while relocated, `set_size` and `reset_size` act on
  that size, and other members' sizes go back to the user's tree. Moving a
  relocated panel wins over its rule until the area is next wide enough.
  `Relocation::when_cramped(target)` (or `.cramped(true)` on a width rule)
  relocates the panel exactly when the layout, with it where the user put it,
  no longer fits its panels' minimum widths.
* **Modes and focus sizing.** `set_mode(PanelMode::Accordion { hide })`
  minimizes (or hides) every other member of the focused panel's group,
  following focus; `PanelMode::Zoom` shows the focused panel maximized;
  `PanelMode::Normal` turns modes off. Modes are transient: they never change
  the minimized or maximized panels and are not saved. In the component,
  clicking a panel the accordion collapsed focuses it (on release, so its
  title can still be dragged), and restoring a zoomed panel (its control, a
  title double click, `esc`, `ctrl+w z`) or minimizing it leaves the mode.
  Every mode change is reported as `PanelEvent::ModeChanged`. A group's
  `grow_focused(weight)` gives the member holding focus that weight until
  the user resizes a divider of the group; `reset_size` or `reset` brings it
  back. A group marked `remember_focus()` keeps its last-focused member while
  focus is elsewhere: `grow_focused` keeps growing it, and the accordion keeps
  it expanded (when any group remembers focus, only such groups act in
  accordion mode).
* **Moves.** `move_panel(k, target)` swaps panels (`Target::Swap`), docks one
  beside another (`Target::Edge`, joining its group or splitting its place),
  stacks it behind tabs (`Target::Stack`) or docks it along a side of the whole
  layout (`Target::Root`). Empty groups disappear and one-member groups merge
  into their parent, keeping proportions. A panel docked along the axis it
  was sized along keeps its cells or share (a 36-column sidebar docked on the
  other side of the document stays 36 columns). Closed and absent panels move
  and resize too, staying hidden.
* **Commands and keys.** `PanelCommand` (focus or move in a direction, next
  and previous panel, grow, shrink, reset size or layout, maximize, minimize,
  close, next and previous tab) runs on the focused panel through
  `PanelLayout::command`. `PanelKeymap::default()` binds them after `ctrl+w`
  (vim-style: `h` `j` `k` `l`, `H` `J` `K` `L`, `<` `>` `-` `+`, `=`, `z`, `m`,
  `c`, `t`), plus `esc` to restore a maximized panel; bind or unbind freely.
* **Events and saving.** Every change is recorded as a `PanelEvent`;
  `drain_events()` takes them and `has_layout_changes()` says whether any is
  worth saving. `snapshot()` / `restore(snapshot)` save and load the layout
  (serde); restoring drops panels the layout no longer has and places new ones
  where the default layout puts them. `save()` / `load(save)` do the same plus
  the adaptive rules' user state (relocated panels' sizes, panels shown despite
  `auto_hide_below`, suspended relocations); a saved `PanelSnapshot` loads as a
  `PanelSave`. `reset()` and `reset_size(k)` restore
  the defaults (a default weight in the group's current units, so it keeps
  its part of the room after a drag); `set_size(k, size)` sets a size the
  application decides, and `requested_size(k)` / `is_default_size(k)` read
  it. The `_at(k, level)` forms (`set_size_at`, `reset_size_at`,
  `requested_size_at`, `is_default_size_at`) act on the member `level` groups
  above `k`'s own, such as the column holding a panel. On a loaded tree,
  `update_group(k, |group| group.set_stack_below(Some(80)))` changes the
  group holding `k` and `update_groups` every group (`Group` has setters for
  its axis, `stack_below`, `grow_focused`, `user_sized`, `keep_one_expanded`
  and `remember_focus`, and `members_mut`); `Node::for_each_group_mut` does
  the same on a saved tree, and `PanelSave::map_keys` /
  `PanelSnapshot::map_keys` rename keys (saved indices to names).
* **Component.** `PanelLayoutComponent::new(id, &layout)` draws the layout as
  bordered panes. Each panel's `PanelContent` gives its title (or tab label),
  right title, footer, own title actions (reported as `PanelEvent::Action`) and
  body, plus optionally a component drawn as its title (`title_content`, e.g.
  its own view tabs), a border scrollbar (`border_scrollbar`), or no pane
  chrome at all (`PanelContent::bare`, for a panel the application frames
  itself). Pointer input drags dividers, runs window controls (shown on the
  focused and hovered panels by default), restores minimized panels on click,
  maximizes on a title double click, switches tabs, and moves panels by
  dragging their title with a preview of where they will go: onto a title row
  to stack, near an edge to dock, in the middle to swap, along the layout's
  outer edge to dock beside everything. Keys go to the keymap first and then to
  the focused panel's body. `PanelFeatures` turns any of this off
  (`PanelFeatures::layout_only()` keeps only drawing), `can_drop` limits where
  panels may go, and `PanelChrome` (or a `ComponentTheme`) styles it, border glyphs
  (`borders`) and the text between tabs (`tab_separator`) included. A title
  padded with spaces is not padded again as a tab. Per panel,
  `PanelContent::min_title_width` overrides the title cells controls leave,
  and `right_title_first` cuts the title rather than drop the right title.
* **Bodies the application paints.** An application that paints panel bodies
  itself gives panels `PanelContent::painted_by_app(title)` (or `bare` with an
  empty body) and draws at an area of the terminal: `paint_at(cx, area)`
  paints the chrome (borders, titles, controls, dividers) and returns a
  `PanelFrame` with the arrangement in terminal cells and each panel's body
  (`frame.body(&k)`: inside its border, its whole place when bare or alone
  and bare, none while minimized); paint bodies there, then
  `paint_overlays_at(cx, area)` for the hovered or dragged divider and the
  drop preview. `frame_at(area)` gives the same frame without painting.
  `event_at(&event, area)` routes an event at that area and returns a
  `PanelRouted`: the outcome, `hit` (`PanelHit::Chrome` for title rows,
  borders, controls, dividers, gestures in progress and keymap keys, or
  `PanelHit::Body(k)` for the panel whose body it belongs to; `is_chrome()`,
  `body()`), and `chrome_changed` when hover or the layout changed what the
  chrome shows. `PanelLayout::chrome_version()` and `gesture_active()` say the
  same outside an event.

```rust
use std::cell::RefCell;
use bmux_tui::composition::TextBlock;
use bmux_tui_components::panel_layout::{
    PanelContent, PanelLayout, PanelLayoutComponent, PanelSpec, Size, column, panel, row, stack,
};

let layout = RefCell::new(
    PanelLayout::new(row([
        panel("files").size(Size::cells(30)),
        column([panel("editor").fill(), stack(["terminal", "log"])]).fill(),
    ]))
    .with_spec(&"editor", PanelSpec::new().closable(false)),
);
let component = PanelLayoutComponent::new("workspace", &layout)
    .contents(|key| PanelContent::new(*key, TextBlock::new(format!("{key} body"))));
```

An application painting bodies itself:

```rust,ignore
let component = PanelLayoutComponent::new("workspace", &layout)
    .contents(|key| PanelContent::painted_by_app(*key));
// Paint: chrome, the bodies, then what the layout highlights over them.
let frame = component.paint_at(cx, area);
for (key, body) in &frame.bodies {
    paint_body(cx, *key, *body);
}
component.paint_overlays_at(cx, area);
// Route: the chrome's events stop here, the rest go to the body under them.
let routed = component.event_at(&event, area);
if let Some(key) = routed.body() {
    handle_body_event(*key, &event);
}
if routed.chrome_changed {
    request_redraw();
}
```

## Panel chrome

`panel_chrome` (feature `panel-chrome`) draws window controls on panes:
minimize, maximize, restore and close. `PanelLayoutComponent` uses it for every
panel; panes drawn on their own, such as a sidebar a host docks, can use it
directly. Window state (which panels are minimized, maximized or closed) lives
in `PanelLayout`.

* **Title-row controls.** `WindowControls::new(shape)` describes a panel's
  controls: `closable`, `glyphs` (`WindowGlyphs::UNICODE`, the default:
  minimize `▾`, restore a minimized panel `▸`, maximize `⤢`, restore a
  maximized panel `⤡`, close `×` and the caps `┤` `├`; `WindowGlyphs::ASCII`:
  `v` `>` `+` `=` `x` and `|` caps; or the application's own), a glyph
  `style`, `hover_styles(hover, close_hover)` with the `hovered` control, and
  the title's `min_title_width` (16 cells by default). `apply(pane)` appends
  them as the pane's last title actions (`minimize`, `maximize`, `close`) in
  one cluster joined to the border, `┤ ▾ ⤢ × ├`; a minimized panel has only its
  restore control (`┤ ▸ ├` on a row, ` ▸ ` alone in a strip). With too little
  room the pane drops the leftmost actions first (the pane's own, then
  minimize, then maximize; the caps go with close) before clipping the title.
  `target(&pane, area, position)` hit tests the pane's own title layout,
  returning `TitleTarget::Control`, `Action` (one of the pane's own actions) or
  `Title`, so clicks agree with what is painted.
* **Visibility and hover.** `shown(false)` leaves the controls off the pane
  (no painting, no hit regions, no targets); applications conventionally show
  them only on the focused panel and the panel under the pointer, so other
  title rows keep the room for their status. A minimized panel always shows its
  restore control. Hover is the application's state: hit test the pointer with
  `target` on the hovered panel's chrome and pass the control to `hovered`; the
  frame painted after shows it.
* **Shapes.** `PanelShape` is `Normal`, `Row` (minimized in a stacked group),
  `Strip` (minimized side by side) or `Maximized`. `minimized_content(id,
  shape, name, style)` is a minimized pane's content: the name down a strip, a
  grapheme a row, or nothing for a row. `WindowControls::strip_width` is a
  strip's width: its padded restore control between the corners.

## Canonical composition

Use `bmux_tui::composition` for child ownership, measurement, placement, and
rectangular styling. A `Surface` owns its background, border, padding, and
child;
`Row` and `Column` own linear placement; wrappers such as `Padding`, `SizeBox`,
`Align`, `Flex`, `Clip`, `StyleScope`, `Visibility`, `Stack`, and `Keyed` each
modify one concern. A component that measures a rectangle is responsible for
painting that complete rectangle. Application-side background extension,
wrapped-row caches, and parallel hit geometry are not supported integration
patterns. Repeated paints are the framework's to reuse: components that report
honest, declared revisions (`ComponentRevision::new`) are drawn from complete
pictures of their last paint by the picture cache (`bmux_tui::picture::cache`).

For arbitrary scrolling, use the `scroll-view` feature and caller-owned
`ScrollViewState`. It provides logical offsets, nested wheel routing,
keyboard/page/home/end navigation, scrollbars and dragging, ensure-visible,
selection autoscroll, and bottom follow.
`ScrollbarAxisLayoutMode::OverlayOnOverflow`
draws an integrated scrollbar over the content only while it overflows, so
content width never depends on overflow. `ScrollExtent` captures a laid-out
viewport's content and visible heights for callers that scroll it outside a
component event pass. For large variable-height collections,
use `virtual-list`: item keys and revisions retain exact current-width layouts,
only viewport-intersecting items paint/register metadata, and keyed top or
bottom anchors survive insertion, removal, reorder, append, and reflow.
For long lists of one-row items, use `uniform-list`: rows are painted on
demand by index, so nothing is built or measured for rows outside the viewport.
Callers own `UniformListState` (selection plus a `ScrollViewState`) and may
drive it with their own key bindings or route events through
`UniformList::handle_event` for arrows, paging, wheel, click-to-select, and
scrollbar dragging.

## Logical content selection

`selection` provides opt-in `ComponentSelectionPolicy`,
`ComponentSelectionState`, styles, outcomes,
and bounded autoscroll cadence. Components register caller-owned logical
identities and source
boundaries; they never derive copied text from terminal cells. Pane content
captures locally while
chrome delegates by default, PanelGroup supplies deterministic sibling ordering
without consuming
divider handles, and TextViewComponent maps wrapped/scrolled visible graphemes
to original UTF-8 offsets
through the scoped paint context. SourceViewer, DiffViewer, and TerminalViewer
selection registrars
accept the same `PaintCx` so their fragments translate and clip with the
surrounding component tree.
SourceViewer and unified DiffViewer map visible rows to canonical source bytes;
DiffViewer declines
ambiguous side-by-side projections. TerminalViewer deliberately selects its
decoded terminal-grid
text document rather than claiming ANSI/control bytes as source provenance.
Editable TextInput
remains isolated from outer selection unless explicitly configured to delegate.
Consumers retain
the BMUX selection controller and own viewport mutation, source resolution, and
clipboard behavior.

The feature-gated `compact` helpers provide grapheme-safe width truncation, rich
metadata header
wrapping, and compact byte formatting. The feature-gated `terminal-viewer` owns
bounded generic
terminal-grid decoding and ANSI preservation; applications remain responsible
for process, shell,
artifact, and recording semantics.

## Live terminal output

The `terminal-view` feature shows a program's output as a terminal shows it,
live.
`terminal_view::TerminalState` is caller-owned: feed it what the program writes
(`feed`), report its end (`finish`), and keep it across frames. It parses
incrementally into a bounded `bmux_terminal_grid` terminal, so painting never
re-parses output. `TerminalViewComponent` paints it in one of two modes:

* `TerminalViewMode::Screen` shows the screen as the program drew it, with
  history above it, including the alternate screen and the cursor. Resize the
  terminal and the program to `TerminalState::requested_size`.
* `TerminalViewMode::Reflow` shows the output as a log, rewrapped to the view's
  width; `max_rows` shows only its end.

```rust
use bmux_tui_components::terminal_view::{TerminalState, TerminalViewComponent, TerminalViewMode};

let mut terminal = TerminalState::new(120, 30, 5_000);
terminal.feed(&bytes); // as output arrives, for example from `bmux_pty`
let view = TerminalViewComponent::new("output", &terminal).mode(TerminalViewMode::Reflow);
```

The view follows new output while scrolled to the bottom. `TerminalState`
implements `scroll_view::ScrollSource` and the view lays out its viewport as
`terminal_viewport_id`, so it works with a pane's border scrollbar and with
`ScrollExtent` wheel handling; `scrollbar` draws one inside the view instead.
Running the program (for example with `bmux_pty`) is the caller's concern.

Views that are rows rather than components (a transcript entry, say) take the
same output as styled lines:

* `TerminalState::window(width, rows)` reflows the output to `width` and returns
  the rows `TerminalRows` asks for (`Tail(n)`, the screen's last rows without
  history as `Viewport(n)`, a `Range`, or `From` an anchor of an earlier window,
  so a position survives reflow at another width), with where each row starts
  and ends and what selecting it copies. A tail captures only the output it
  shows, so following a running program stays cheap.
* `TerminalState::screen_window(columns, rows)` crops the screen as drawn, for
  full-screen programs, which cannot be reflowed.
* `terminal_grid_line` turns one grid row into a styled line, the same way.

`TerminalStatus` says how the program ended: `Exited` with its code,
`Signaled`, `TimedOut` or `Cancelled`.

`ScrollViewComponent::fill` makes a scroll view take whatever area layout gives
it, measuring its content at that width, for scrolled content whose size is not
known when the view is built.

## Activity spinners

The `spinner` feature's `spinner::Spinner` maps elapsed time to a frame, so a
spinner turns at the same speed however often the application redraws. Measure
elapsed time from one shared epoch to keep every spinner on screen in step.
Presets are `braille`, `dot` and `ascii` (also by name with `Spinner::named`);
`Spinner::new` takes custom frames and `Spinner::fixed` one frame for when
motion is off. `width` is the widest frame in cells, for reserving space, and
`next_change` says when to redraw next (`None` for a fixed spinner).

```rust
use bmux_tui_components::spinner::Spinner;

let spinner = Spinner::braille();
let span = spinner.span(epoch.elapsed(), style);
let redraw_in = spinner.next_change(epoch.elapsed());
```

## Trailing list segments

`SelectableListItem::trailing` attaches a segment, such as a count or status,
after an item's first line. The list places it at the width each row is
painted (after the highlight prefix and any scrollbar gutter) with
`bmux_tui::text::place_trailing`, so callers never measure rows themselves.
`TrailingPlacement` chooses `TrailingAlign::AfterContent` or
`TrailingAlign::Right`, the gap, and `keep_visible`: when set, long content is
shortened with an ellipsis instead of pushing the segment out of view.

```rust
use bmux_tui::prelude::{TrailingAlign, TrailingPlacement};
use bmux_tui_components::selectable_list::SelectableListItem;

let item = SelectableListItem::rich("app", "src/app.rs").trailing(
    "+12 −3",
    TrailingPlacement::new(TrailingAlign::Right).keep_visible(true),
);
```

`SelectableListHighlightPolicy::styled(style)` draws the highlight symbol in
`style` patched over the selected row's style (for example an accent `▌` bar),
while the separating space and the label keep the row style.

`SelectableListItem::background` paints one row on a color across its whole
width, in place of the background its state style would give it (span
backgrounds still apply), for row-level highlights such as a flash that fades
out by blending with `Color::mix` each frame.

## Diff row layout

The `diff-viewer` feature exposes `diff_viewer::layout_diff_row`, which lays out
one logical diff item at a given width so a virtualized caller (for example a
`VirtualList` item) builds only the rows it shows. An item is either a unified
line (`DiffRowItem::Unified`: kind, old/new line numbers, content) or a
side-by-side pair (`DiffRowItem::SideBySide`: optional old and new
`DiffRowCell`s, each with its own line number). Content is a `DiffRowText`:
the line text, sorted intra-line `ChangedRange`s, and sorted caller-supplied
`DiffSyntaxRange` byte ranges (for example syntax tokens).

```rust,ignore
use bmux_tui_components::diff_viewer::{
    DiffGutterShape, DiffLineKind, DiffRowGutter, DiffRowItem, DiffRowOptions,
    DiffRowOverflow, DiffRowText, DiffViewerStyle, intraline_changed_ranges,
    layout_diff_row,
};

// Once per document: every row shares this gutter, so all rows align.
let gutter = DiffRowGutter::for_max_line_number(max_line, DiffGutterShape::LineNumbersThenMarker);
let options = DiffRowOptions::new(gutter).with_overflow(DiffRowOverflow::Wrap);

// Once per changed line pair (cache it with the item).
let changes = intraline_changed_ranges(old_text, new_text).unwrap_or_default();

let layout = layout_diff_row(
    DiffRowItem::Unified {
        kind: DiffLineKind::Added,
        old_line: None,
        new_line: Some(42),
        text: DiffRowText::plain(new_text).with_changed_ranges(&changes.new),
    },
    width,
    options,
    &DiffViewerStyle::default(),
);
let rows = layout.rows(); // each exactly `width` cells
```

Geometry and mapping:

* `DiffRowGutter` is derived once per document from the largest line number.
  `unified_width` and `side_width` report its cells. A number with more digits
  than the gutter shows a right-aligned `…`, never a partial number.
  `DiffGutterShape::LineNumbersThenMarker` shows both numbers then the marker;
  `MarkerThenLineNumber` is the compact single-number shape used by the
  whole-document card.
* Overflow is explicit: `Wrap` (grapheme boundaries; a grapheme wider than the
  whole content area gets its own unpainted row), `Truncate` (one row, `…` in
  the last cell when clipped), or `Scroll { offset }` (one row from a display
  column; graphemes cut by an edge leave blank cells).
* Narrow columns degrade explicitly (`DiffGutterMode`): the full gutter when it
  fits (content may then have no cells), otherwise only the marker cell from two
  cells, content only at one cell. Width zero yields one empty row with no
  segments. Side-by-side rows put a one-cell divider between the columns from
  three cells; `DiffSplitColumns` chooses an even split or a fixed old width.
* `DiffRowLayout::segments` maps every row of every present column to its
  `DiffSourceSide`, line number, content cells, UTF-8 byte range, grapheme
  range, and the column of its first painted grapheme. Rows added below the
  shorter side of a pair map to the end of that side's line.
  `DiffRowLayout::selection_cells(segment)` returns the row's selection units
  (cells and source bytes of every painted grapheme, at item columns), to
  register as a `selection::SelectionTextRun` with its origin at column zero of
  the segment's row.
* Tabs expand to tab stops: `DiffRowOptions::tab_width` (default
  `DEFAULT_DIFF_TAB_WIDTH`, eight; `with_tab_width`) sets the interval, counted
  in display columns of the whole line as if unwrapped. A tab paints as spaces,
  stays one unit mapped to its source byte (hits, `source_cells`, and selection
  units cover its whole expansion), moves to the next row whole when wrapping,
  and never occupies more cells than the content area.
* `diff_row_height(item, width, options)` returns the height `layout_diff_row`
  would produce, from the same wrap geometry, without building rows: one pass
  over the graphemes and no allocation. Use it to measure items that are not
  painted, for example as a virtual-list `measure_hint`.
* `DiffRowLayout::hit` resolves a cell to side, line, gutter or content, and the
  byte/grapheme under it; `source_cells` returns the painted cells covering a
  byte range. Graphemes are placed with `text_width::painted_grapheme_width`, so
  hit regions, selection geometry, and painted cells agree for CJK, emoji,
  combining marks, zero-width characters, tabs, and control characters.

`intraline_changed_ranges` compares a removed line with the added line that
replaced it by token (word runs, whitespace runs, other graphemes) using the
same LCS as line diffs, returning disjoint grapheme-aligned ranges per side and
merging ranges separated only by whitespace. Lines without a shared
non-whitespace token, or comparisons beyond the LCS budget, produce one range
per side; lines over 2,000 graphemes return `None`.

The whole-document APIs (`diff_viewer_rows*`, `diff_viewer_document_*`) render
their card rows through `layout_diff_row` with unchanged output.

## Moving through lists

* An open select scrolls in the rows below its closed row: those its parent
  assigns and the clip shows. Painting, hit regions, keys and the wheel share
  that one area, it opens on the selected option, and a scrollbar shows while
  options overflow. Up and Down open a closed select; set
  `SelectDropdownPolicy::arrows_open` to `false` to leave them to the form.
* `PageUp`, `PageDown`, `Home` and `End` move the selection in tables, trees and
  open selects, skipping disabled rows; a page keeps one row of overlap. A
  `SelectableList` scrolls by pages without moving its focus unless
  `SelectableListKeyboardPolicy::page_moves_focus` is on.
* `TableComponent::header_click` returns the column whose header an event
  clicks. Tables otherwise ignore such clicks, so ask before `handle_event`. The
  table changes nothing itself: the caller sorts its rows and sets the column's
  sort indicator.

`type_to_find::TypeToFind` finds an item by the start of its label in lists,
menus, selects and trees. The caller keeps it beside the control's state and
passes the time. Offer an event to it first:

```rust,ignore
let outcome = match tree.type_to_find(&mut finder, &event, now) {
    TreeViewOutcome::Ignored => tree.handle_event(&event, &layout, cx),
    found => found,
};
```

Labels match by grapheme, ignoring case. Repeating one letter goes through the
items that start with it, a pause (`TypeToFind::timeout`, one second by default)
starts a new query, and disabled items are skipped. While a query is active,
Space belongs to it instead of choosing an item.

## Rich and large tree views

The `tree-view` feature's `TreeViewItem` carries a plain `label` or a styled
`rich_label` (`TreeViewItem::rich`, `.rich_label(line)`), plus right-aligned
`trailing` decorations such as counts or badges (`.trailing(lines)`,
`.trailing_decoration(line)`). Span styles are patched over the row's state
style; disabled rows patch the disabled style over them.

```rust,ignore
use bmux_tui::prelude::{Line, Span};
use bmux_tui_components::tree_view::{
    TreeViewComponent, TreeViewItem, TreeViewLabelOverflow, TreeViewTrailingLayout,
};

let item = TreeViewItem::rich("src/lib.rs", Line::from_spans([Span::styled("lib.rs", file)]), 1)
    .trailing_decoration(Line::from_spans([Span::styled("M", modified)]))
    .trailing_decoration(Line::from_spans([Span::styled("+12", added)]));

let tree = TreeViewComponent::new("files", &items, &state)
    .items_revision(items_generation)
    .trailing_layout(
        TreeViewTrailingLayout::new()
            .min_label_width(6)
            .label_overflow(TreeViewLabelOverflow::Ellipsis),
    );
```

Row geometry, in order: the selection bar column (when set), indentation,
disclosure marker, one separator cell, then the room holding the label and
decorations. `TreeViewComponent::selection_bar(TreeViewSelectionBar::new("▌",
accent))` reserves the symbol's width on every row and draws it, patched over
the row style, on the selected row only, so the selection stays visible without
relying on color; a row narrower than the bar shows blank cells.
`TreeViewTrailingLayout`
makes narrow rows explicit:

* Decorations sit against the row's right edge, `gap` cells after the label
  and `spacing` cells apart, measured by display width.
* They are shown only while `min(label width, min_label_width) + gap +
  decorations` fits the room. Otherwise whole decorations are hidden starting
  with the first (leftmost), so put the most important decoration last. A
  decoration is never cut and never overlaps the label.
* The label takes the remaining room and is shortened by `label_overflow`:
  `Clip` (the default; a wide grapheme that would straddle the edge is
  omitted) or `Ellipsis`. A spare cell becomes padding, so decorations stay
  flush right.
* An indentation wider than the row hides the marker, label, and decorations
  while the row keeps its width and hit region.
* The intrinsic width includes the gap and every decoration.

A click selects a row; with `.toggle_on_click(true)` a click on an expandable
row also toggles its expansion and reports `TreeViewOutcome::Toggled`, as file
trees usually do. Leaf rows still only select.

Scale: the tree is one leaf whose height is its visible row count, placed in a
`ScrollViewComponent` (or another clipping parent). Painting, row hit regions,
and semantic regions cover only rows inside the paint clip, and a pointer
position maps to its logical row through the event transform, so hits stay
correct at any scroll offset. Pass `items_revision` (changed whenever any item
changes) to retain the visible-row projection and intrinsic width in
`TreeViewState` across frames until the expansion changes; the revision then
hashes the token instead of every item. A tight layout width never measures
labels. `visible_count`, `visible_source`, `visible_row_of`, and `row_rect`
read the same projection (for example to ensure the selected row is visible).

State is keyed: expansion is a set of item ids (`set_expanded`,
`set_expanded_ids`), and keyboard and pointer selection record the selected
item's id, so the selection follows its item when rows above it appear or
disappear. `set_selected_id` selects by id; while that item is hidden or
absent no row is selected and the id is kept. `set_selected_visible` selects a
row position and clears the id. `TreeViewComponent::selected_visible` resolves
the keyed row against the current items.

## Canvas

`canvas::Canvas` (feature `canvas`) plots caller-owned points, lines,
rectangles and circles in data coordinates (`CanvasBounds`). It draws into a
`bmux_tui::subcell::SubcellRaster` at Braille resolution and composes each
cell by `CanvasGlyphPreference` (an exact half block or quadrant where one fits,
otherwise Braille). Point markers stay text overlays unless
`CanvasPolicy::rasterized_points` puts them in the dot grid.

By default a line or rectangle with a corner outside the bounds is skipped
(`CanvasClipping::Drop`). `CanvasPolicy::clip_to_bounds` draws its visible part
instead; shapes inside the bounds look the same either way. For strokes,
Béziers, arrowheads and priority inks in screen coordinates, use
`SubcellRaster` directly.

## Plane camera, index and overview

The `plane` feature holds the parts of a zoomable, pannable plane that do not
depend on how its items are drawn. Items are caller-owned `ItemId`s placed at
`WorldRect`s in world coordinates (one unit is one cell at zoom 1).

* `plane::PlaneState` is caller-owned camera state (serializable; the viewport
  and the last step time are layout write-back and transient). It maps world
  to screen and back, zooms around a screen point (composing repeated zooms
  through the target camera, so a zoom started mid-animation continues
  smoothly), pans, drags, frames bounds, focuses and reveals items, scores
  keyboard navigation by `Heading`, lists visible items and hit tests with at
  least a one-cell target per item.
* Motion eases exponentially in log-zoom. BMUX never reads a clock:
  `PlaneState::advance(now, frame_interval)` (or `advance_to` with a frame's
  `PresentationClock`) steps the camera and returns when the next frame is due,
  or `None` once it has arrived; schedule that instant with a keyed runtime
  timer.
* `plane::PlaneIndex` is a deterministic uniform grid (`BTreeMap` buckets of
  sorted orders) over item rectangles. Visibility and hit tests examine the
  items near the query, not the whole plane, and a query holding the whole
  plane walks the items in order without gathering buckets;
  `PlaneIndex::last_query` reports the work done. `query_into` and
  `PlaneState::visible_into` fill a caller's vector, so a frame reuses one.
* `plane::OverviewLayout` (the small map of the whole plane with the visible
  region outlined) and `plane::ZoomControl` (the `− ━━●─┆── + 100%` slider)
  paint on a Braille `SubcellRaster` with caller-supplied `PlaneStyles`
  (`From<ComponentTheme>`), and map pointer cells back to a world point to
  jump to, or to zooming out, in, or to a zoom on the track. For a dense plane,
  `OverviewLayout::paint_shaded` draws the map shaded instead
  (`plane::OverviewShading`): two square pixels per cell (`▀` over its
  background) tinted by the zones (`plane::OverviewZone`) and the visible
  region and blended toward each `OverviewItem`'s tone by how much of them
  items cover, with emphasised items and the visible region's outline (at
  least `min_outline` cells) as Braille dots on top. It is opt-in, so bdag's
  dotted overview is unchanged.
* `plane::PlaneConfig` sets the zoom limits (`0.004..=3` by default), fitting
  and reveal margins, motion constants, navigation scoring and the
  `DetailThresholds` that pick an item's `DetailLevel` (`Live`, `Reflowed`,
  `Thumbnail`, `Label`, `Point`) from its on-screen size. `Live` needs the
  reflowed size as well as zoom 1, so with the defaults `Live`/`Reflowed`,
  `Label` and `Point` are exactly bdag's card, pill and dot at every zoom.

Arithmetic is IEEE operations, fused multiply-adds and `libm`, so results are
the same on every system. With the defaults the camera, overview and zoom
control reproduce bdag's asset graph canvas exactly; `tests/plane_parity.rs`
replays sessions recorded from bdag's own code.

## Plane connectors

`plane::connectors` (feature `plane`) draws the lines between items on a plane.
A `Connector` is a world-coordinate route in `bmux_arrange`'s contract
(alternating curved gap segments and straight layer segments) between two items'
`ItemBounds`, with a `ConnectorInk` (priority, colour, fade factor). A
`ConnectorLayer` projects routes through a `WorldToScreen` projection (the
plane's camera, or any closure), culls those off its area, and strokes them on a
Braille `SubcellRaster`, lowest priority first. With arrowheads on, each route
ends in a dot arrowhead before its target, on the target's port line, and route
ends snap to their items' ports so strokes meet arrowheads at any camera offset.
Left-to-right and top-to-bottom flows are supported. Paint the layer before the
items: connectors go under them. The layer reproduces bdag's asset-graph edges
cell for cell; the module docs give the camera formula that parity needs.

A slice of connectors is the simple form. A large plane describes its
connectors through a `plane::ConnectorSource` instead (a count, and per index
the world bounds, the route, the target and the ink;
`ArrangedPlane::connector_source` is one over an arrangement's routes, with
bounds kept beside them). Each frame a plane asks for every connector's bounds,
for targets until one is drawn larger than a point (deciding arrowheads), and
for the route and ink, at most once each, only of connectors whose bounds touch
the viewport grown by three cells. A `ConnectorSelection` holds those and
reuses its buffers frame after frame. Drawing a selection draws exactly what
the whole set draws.

The raster interns each connector's style once (a `SubcellStroke` for all its
segments; cells are eight bytes: dots, priority and an ink index), applies each
dot straight to its cell, samples a segment already on the raster without
clipping it, and paints its glyphs without building a string per cell
(`PaintCx::rasterize_chars`); `SubcellRaster::reset` reuses its storage.

## Plane drawing

`plane::Plane` paints a whole plane frame in one pass: zone bands, then one
Braille raster with the connectors, the items drawn as points and the
arrowheads, then cards and pills (by layer, the selection on top), then zone
labels and point labels sharing one `plane::Occupancy`, then the overview and
the zoom control. Only items the `PlaneIndex` reports as visible are looked up
(through the caller's `plane::PlaneItems`) and drawn.

* `plane::PlaneItem` describes an item: its `ItemId`, world rectangle, layer,
  label (plus the whole name shown while hovered and the label beside its
  point), tone and `ItemEmphasis` (an `ItemRole` — selected, hovered, marked,
  upstream, downstream, other — and hovered, faded, folded and tone-border
  flags). Its `DetailLevel` picks a card (rounded, heavy when selected, double
  when folded, with a status stripe and the caller's interior lines from
  `PlaneItems::card_lines`), a one-row pill, or a sub-cell point (ringed when
  selected). The hovered item widens to its whole name, kept on the viewport.
* `plane::LabelPolicy` places point labels by role, then degree, never over
  items or other labels (the hovered item's label is forced and flips left at
  the right edge); `plane::Occupancy` and `plane::Claim` are reusable.
* `plane::Zone` is a nested zone as per-layer spans (`bmux_arrange`'s regions):
  bands tinted toward a hue per outermost zone, bridged between neighbouring
  layers, inner zones fading in from `ZoneConfig::inner_zoom`, with map-like
  labels (outer zones when zoomed out and several exist, inner zones above
  their first span).
* Colours come from `plane::PlanePalette` in `PlaneStyles`
  (`From<ComponentTheme>`); blends are exact for RGB colours. What colours
  cannot show comes from `plane::PlaneCues`: the theme's muted and border
  modifiers, and, where a blend cannot happen (a `Color::Default` canvas, as
  under `ComponentTheme::terminal_default()`), a modifier for faded items
  (`PlanePalette::fade_style`) and for emphasis whose background cannot be
  tinted, with zone bands drawn as a stipple of `·` in the zone's hue.
* The paint registers a grab/grabbing canvas hit region and an action (hand
  pointer) region per card and pill over the cells it is drawn on (a widened
  one's widened cells; not while dragging), records the viewport
  in the `PlaneState` (write-back), can frame the first frame
  (`PlaneState::frame_initial`) and keep an item in view across resizes, and
  returns the overview and zoom-control layouts. The overview draws items as
  dots by default. `Plane::overview_shaded_when_dense` (recommended) shades it
  from `OVERVIEW_SHADING_THRESHOLD` (1024) items (the outermost zones' hues,
  each item's `PlaneItems::overview_tone`, by default its tone), where a dotted
  map would be a field of full Braille cells, and keeps dots below;
  `Plane::overview_shading` chooses the shading at any size. The default stays
  dotted so an existing overview never changes with an upgrade.
* `Plane::paint_with_scratch` paints the same frame reusing a caller-owned
  `plane::PlaneScratch` (the visible items, orders, raster, connector selection,
  occupancy and label candidates), and `Plane::connector_source` draws a
  `ConnectorSource`; with both, a frame of a 3000-item plane allocates a few
  hundred bytes per visible item and little else.
* The pieces are public for applications composing their own paint:
  `plane::ZonePainter` (bands and zone labels), `LabelPolicy::place_by` (point
  labels for items lent by position, with a reusable `LabelScratch`), and
  `plane::ItemPainter` (cards, pills and points), which reports each drawn
  item's cells and every widened item to an `ItemSink`; `ItemHits` is the
  plane's own sink, registering `{prefix}.item.{id}` hit regions and listing
  the widened items and what is drawn over them (`ItemHits::expanded`).

With bdag's palette the paint reproduces bdag's asset graph canvas cell for
cell; `tests/plane_drawing_parity.rs` replays scenes recorded from bdag's own
drawing code.

## Plane interaction

`plane::PlaneController` (feature `plane`) is the plane's caller-owned pointer
and keyboard controller. `handle_mouse(event, &mut PlaneState, context, now)`
moves the camera and returns a `PlaneResponse`: a `PlaneOutcome` and, when a
motion started, when its first animation frame is due. It never touches
application state; the outcome says what happened and the application applies
its own policy:

* wheel notches zoom around the pointer (shifted or horizontal ones pan);
* a left or middle press starts a gesture the controller captures until the
  release, even outside the viewport; travel of a cell or more pans the camera
  with the pointer, or with ctrl draws a box (`BoxSelecting`, painted by
  `paint_box`) whose release reports the items it touches (`BoxSelect`);
* a release without travel is a `Click { item, modifiers }` (bdag: ctrl
  toggles, alt adds a range, otherwise select), an `Activate` on the selected
  item, or an `EmptyClick`;
* presses and drags on the overview jump the camera (`OverviewJump`);
* pointer moves report `Hover` only when the hovered item changes;
* a right press reports `ContextAt { item, point }` for a context menu.

`PlaneInputContext` carries the `PlaneIndex`, the overview as drawn, the
selection and the items drawn beyond their world rectangles
(`ExpandedItem`s, recorded while painting: `PlanePaint::expanded`), which are
hit where they are drawn. The list also holds every item drawn after a widened
one over some of its cells (the selection), in paint order, so the pointer hits
whatever is drawn on top. Keys are bound by the application: `pan`, `zoom_in`, `zoom_out`, `fit`,
`focus` (reading zoom, then detail), `frame_items` and `move_selection` are
methods. `kick` and `frame` replace a frame timer loop: schedule the instant
they return with a keyed runtime timer. With the default `PlaneInputConfig`
the controller reproduces bdag's graph canvas input event for event;
`tests/plane_interaction_parity.rs` replays sessions recorded from bdag's own
code.

## Plane live items

An item whose `PlaneItems::content` returns a `plane::ItemContent` embeds any
bmux component (`ItemContent::component`, `ItemContent::element`) or a paint
closure (`ItemContent::paint`). The plane paints it live, at full detail, inside
the item's projected rectangle, framed by default like a card (border coloured
by emphasis, heavy when selected or focused, a title with a `●` in the item's
tone), under an inherited style carrying the card background. Items without
content keep the card, pill and point drawing unchanged (bdag parity holds).

As the camera zooms out, embedded content steps down a ladder chosen by
`DetailThresholds::content_level` with `plane::ContentThresholds`, so almost no
component needs a custom renderer:

* `Live` at zoom 1 (within `DetailThresholds::live`), and `Reflowed` while the
  content rectangle is at least `ContentThresholds::reflowed` (16 x 4 by
  default, or the item's `ItemContent::readable`): the component is laid out
  and painted at the size it gets, as components paint into whatever rectangle
  they get;
* `Thumbnail` while it is at least `ContentThresholds::thumbnail`: the
  component recorded into a picture at its natural size and drawn scaled by a
  `plane::ThumbnailRenderer` (`Plane::thumbnails`); the default,
  `ProjectedPictures`, uses `PaintCx::draw_picture_projected`, which resamples
  the picture at any scale (a renderer that refuses a projection gets the label
  instead: the plane asks `ThumbnailRenderer::supports` first, so no picture is
  recorded in vain);
* `Label` (the pill) and `Point` (a dot), as for any item.

`ItemContent::thumbnail` and `ItemContent::summary` override the thumbnail and
label levels per item (a chart can show a sparkline as its label).

Thumbnails and bodies are drawn from the framework's picture cache whenever the
content declares its revision (its component's `Component::revision`, or
`ItemContent::revision` for a closure or a component that declares none): the
picture at the natural size is recorded once per item, content revision,
natural size and style (`PaintCx::record_component_retained`) and drawn through
whatever scale each zoom gives, and the scaled drawing itself is replayed
exactly while the plane pans at one zoom (the renderer declares
`ThumbnailRenderer::revision`; `ProjectedPictures` does). Live and reflowed
bodies are drawn from their pictures at any layout size, a body that ignored
its tight constraints included (clipped to the item, as painted).

Live and reflowed items are laid out once per paint, painted from that layout
in a child context clipped to their visible cells, and reported in
`PlanePaint::live` (`plane::LiveItem`: layout, origin, visible cells). The
caller-owned `plane::LiveInput` routes events through exactly those layouts,
transforms and clips: a press inside a live item focuses it (and captures the
pointer when the component consumes it), drags and releases follow the capture,
pointer moves go to the item under the pointer, the wheel goes to it only when
it has the keyboard, and keys and paste go to the focused item while it is live.
Route events through `LiveInput::route` before the `PlaneController` (unless the
controller has a press in progress) and hand on whatever it does not consume.
Offscreen items are neither painted nor reported and receive nothing.

## Plane arrangements

`plane::ArrangedPlane` (feature `plane-arrange`) builds a plane from a
`bmux_arrange` arrangement in one call: `ArrangedPlane::arrange(&input,
item_id)` arranges an `Input` and converts placements into a `PlaneIndex`, links
into connector routes and regions into zone spans, keyed by the caller's
`ItemId`s. `items`, `connectors` and `zones` build the `PlaneItem`s (degree and
folded flag filled in), `Connector`s and `Zone`s with the caller's labels and
inks, and `options` carries the arrangement's direction as the connector flow
and its layer gap as the zones' bridge gap. `examples/plane_showcase` puts live
tables, charts, code viewers and text on such a plane.

For a graph that grows while it is shown (a live task graph),
`ArrangedPlane::arrange_with(&input, &hints, item_id)` arranges with
`bmux_arrange::Hints` (the previous arrangement and pinned items), so items
keep their layers and order, components stay put and unchanged components are
placed exactly as before. Item ids come from the caller's mapping, so they stay
stable; `item_of` finds the `ItemId` an arrangement id is drawn as (a fold's
for its members). `lineage(selected)` gives a `plane::Lineage` whose `role(id)`
is `Selected`, `Upstream`, `Downstream` or `Other`; `anchor` and
`restore_anchor` (over `PlaneState::anchor` / `restore_anchor`) keep the
selection at the same screen point across the relayout. `fold(item)` maps a
folded placement to its zone and members, and `clusters(summary)` describes
each fold as a `plane::ClusterSummary`.

## Plane motion, clusters and authoring

* `plane::ItemTransitions` eases items between arrangements:
  `retarget(now, &index)` moves each item from where it is drawn to its new
  rectangle, fades new items in and gone ones out; each frame draw
  `index(now)` with `items(&items, canvas, now)` (rectangles as drawn, tones
  fading), bend routes with `route(points, from, to, now)`, and schedule
  `advance(now, frame_interval)`'s instant. `TransitionConfig::REDUCED` applies
  every change at once (reduced motion).
* `plane::ItemLift` lifts one item out of its arrangement: `lift(id, slot,
  to, now)` eases its drawn rectangle from its slot toward `to` (and
  `retarget`, `place` at once, `land` back into the slot, `advance` ending the
  lift once landed), on the caller's clock. Each frame give `lifted(now)` to
  `Plane::lifted`: the slot stays reserved and empty, and the item is drawn at
  its lifted rectangle above connectors, items and labels, its live content laid
  out at that size, its cells last in `PlanePaint::expanded` and
  `PlanePaint::live`; give its id to `PlaneInputContext::lifted` so the
  controller hits it where it is drawn, not in its slot.
* `plane::ActivityClock` is a caller-clocked phase for animated status: per
  item `phase(since, now)`, a smooth `pulse`, a spinner `frame`, or a `tone`
  pulsing toward another colour; `ActivityClock::REDUCED` holds every phase
  at 0 and asks for no frames.
* `plane::ClusterItems` draws the items listed with a `ClusterSummary` as a
  folded group: the name with its member count, the rolled-up status ink as
  tone and border, and a card interior with the count, status text and a
  per-status bar. Summaries are ordinary items: placed, hit tested and
  selected like any other.
* `plane::PlaneEditor` (opt-in) sits in front of a `PlaneController`: dragging
  an item past the drag threshold reports `EditOutcome::Moving` and `Moved`
  (pin the item where it was dropped so relayout keeps it), and dragging from
  a hovered item's port (`plane::ItemPorts`, one cell each on the item's port
  line) draws a connector to the pointer and reports `Connected { from, to }`.
  Other events go to the controller, whose `PlaneOutcome`s are unchanged
  (`EditResponse::Plane`). Dragging a corner or edge of a hovered card
  (`plane::ItemHandles`, its border cells minus its ports) reports
  `EditOutcome::Resizing { item, handle, rect }` for a live preview
  (`PlaneEditor::resizing`) and `Resized { item, rect }` on release, within
  `plane::ResizeConfig`'s minimum size and optional aspect ratio (corners only
  with `edges: false`); pills and points have no handles. `PlaneEditor::paint`
  draws and registers the ports and handles (`{prefix}.handle.{nw..w}.{id}`,
  with resize pointer shapes) from the same cells the gestures hit.

## A world of planes

The `world` feature places components on surfaces in 3D and draws them in
perspective. A `world::World` is built each frame from caller state, like
`PlaneItems`: each `world::Surface` is a component (or a paint closure told how
it is seen, `SurfaceFrame::view`) with a stable caller-owned `SurfaceId`, a size
in cells and a `Placement` (centre, right and up directions, the world width of
a column; a row is `cell_aspect` columns tall). `World::layout(camera,
viewport)` is pure: each surface's `SurfaceView` (its one projective
`Projection`, depths and on-screen `scale_at`), the cells it is drawn in, the
`PictureMapping` of each draw, the painter's order (layer, farthest first, then
id) and why the others are `Culled` (behind the camera, beyond the far plane,
from behind unless two-sided, side-on). A surface crossing the near plane is
cut there at cell centres, in row runs. `World::paint` draws that layout: each
surface's picture comes from the picture cache (recorded once per content
revision, only resampled while the camera moves), and the whole world is drawn
from one picture while nothing changes. A surface faced head-on at scale one is
an integer translation and is drawn exactly.

`world::WorldInput` (caller-owned focus and capture) routes each event to the
front-most surface showing the pointer's cell, localized into its cells with
`EventCx::with_mapping`, so hit tests inside surfaces are exact through any
perspective; the wheel and keys go to the focused surface. `world::OrbitCamera`
and `world::CameraController` orbit, pan, dolly and change the field of view,
fit every surface into the viewport, and face one surface head-on.
`Plane::detail_scale` lets a plane drawn on a tilted surface choose each item's
detail by how large it is finally drawn. `examples/world_showcase` puts live
panels and a small plane in such a world.

## Component conventions

Interactive components should follow the same shape as the existing text input
control:

* `*State` stores runtime UI state such as focus, hover, pressed, drag, cursor,
  selection, and scroll offsets.
* `*Policy` declares behavior such as keyboard handling, mouse support,
  activation, dragging, resizing, and bounds rules.
* `*Styles` or `*Theme` stores rendering configuration.
* `*Outcome` reports whether an event was ignored, handled, needs redraw, or
  produced a semantic action.

Mouse capability is first-class. Components that handle pointer input should
make that behavior explicit in policy rather than hiding it in ad hoc event
branches.

Components in this crate must remain domain-neutral. Generic UI panes, buttons,
forms, lists, dialogs, and surfaces are in scope; product-specific BMUX behavior
belongs in applications or plugins.

## Application integration boundary

Applications should compose these controls at their renderer boundary and
request exact production
features. Product-specific recipes and workflow semantics remain
application/plugin-owned; do not
move them into this crate to eliminate a thin adapter. Direct `bmux_tui`
primitives remain
appropriate for full-canvas underpaint, terminal media placement,
domain-specific drawing, and
component implementation internals. Reusable controls, chrome, composition,
scrolling, and
interaction policy belong here rather than in application-local raw rendering.
Ordinary reusable
components paint through `PaintCx`; scratch-frame adaptation and unrestricted
`Frame`/buffer access
are backend/runtime concerns, not an application integration model.

`bmux_tui` intentionally carries keyboard events and foundational text-edit
painting in its
baseline primitive API. Applications should use `TextInputComponent` or
`TextInputBoxComponent`
from this crate; the foundational `bmux_tui::input::TextInput` leaf is an
implementation detail for
component authors and is not prelude-exported. `TextInputState` owns the edit
buffer, cursor,
selection, pointer gesture, and viewport offset; `TextInputPolicy` owns
keyboard, mouse, edge, and
outer-selection behavior. Component-owned optional dependencies—including
terminal-grid and Unicode
helpers—remain isolated behind component features and the repository
feature-matrix guard.

## Text-input undo/redo bindings

With the `text-input` feature, `TextInputControl` delegates history to its
`bmux_text_edit::TextEditBuffer`; it does not maintain a separate undo engine.
Default history bindings are ctrl-Z/super-Z for undo and ctrl-shift-Z,
super-shift-Z or ctrl-Y for redo. These operate only when the terminal reports
those exact key strokes. A recognized action with no history returns
`TextInputOutcome::Redraw` without modifying text or falling through to another
shortcut. `policy.keyboard.enabled = false` disables keyboard handling,
including
history actions supplied by an adapter.

`TextInputHistoryBindings` contains borrowed `undo` and `redo` key lists. Supply
resolved application configuration through `with_history_bindings` on either
`TextInputControl` or `TextInputComponent`. Explicit lists replace defaults;
empty lists independently disable an action, and `disabled()` disables both.
A stroke appearing in both lists resolves to no history action. Ordinary text
editing continues through the configured text keymap.

```rust
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::text_input::{
    TextInputControl, TextInputHistoryBindings, TextInputOutcome,
    TextInputPolicy, TextInputState,
};

let policy = TextInputPolicy::chat_composer();
let undo_keys = [KeyStroke::simple(KeyCode::F(7))];
let control = TextInputControl::new(&policy).with_history_bindings(
    TextInputHistoryBindings { undo: &undo_keys, redo: &[] },
);
let mut state = TextInputState::new(TextEditBuffer::from_text("before"));
state.buffer_mut().insert_str(" after");
assert_eq!(control.handle_key(&mut state, undo_keys[0]), TextInputOutcome::Edited);
assert_eq!(state.buffer().text(), "before");
// Redo remains available in the editor, but has no keyboard binding here.
assert!(state.buffer().can_redo());
```

Applications with an existing semantic keymap can instead call
`handle_key_with_history_action(state, stroke, action)`, where `action` is
`Option<TextInputHistoryAction>` (`Undo` or `Redo`). This result is
authoritative:
`None` bypasses all history bindings, including defaults, rather than falling
back to a hardcoded ctrl-Z handler. Other editing still uses the ordinary text
keymap; `None` is not a blanket instruction to ignore the key.

```rust
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::text_input::{
    TextInputControl, TextInputHistoryAction, TextInputOutcome,
    TextInputPolicy, TextInputState,
};

let policy = TextInputPolicy::chat_composer();
let control = TextInputControl::new(&policy);
let mut state = TextInputState::new(TextEditBuffer::from_text("before"));
state.buffer_mut().insert_str(" after");
let stroke = KeyStroke::with_modifiers(
    KeyCode::Char('z'), Modifiers { ctrl: true, ..Modifiers::NONE },
);
// A disabled/unmapped semantic result does not trigger default undo.
assert_eq!(
    control.handle_key_with_history_action(&mut state, stroke, None),
    TextInputOutcome::Ignored,
);
assert_eq!(state.buffer().text(), "before after");
assert_eq!(
    control.handle_key_with_history_action(
        &mut state, stroke, Some(TextInputHistoryAction::Undo),
    ),
    TextInputOutcome::Edited,
);
```

Keep binding slices alive as long as the control/component borrows them. Resolve
remapping, explicit disablement and application shortcut precedence before
passing the semantic action; do not call the default history handler afterward.
Undo storage bounds, oversized-edit clearing and serde omission are documented
in the `bmux_text_edit` README.

### Rebinding text-input editing keys

`with_text_bindings(&bindings)` on `TextInputControl` or `TextInputComponent`
routes every non-insert editing key through a `bmux_text_edit` `TextBindings`
table, including undo/redo (the table then supersedes the history bindings in
`handle_key`). Unbound printable strokes are still inserted, Enter keeps its
`KeyboardPolicy` behavior, `selection_keys` still gates selection actions, and
vertical moves keep edge signals and soft-wrap-aware movement.
`policy.keyboard.keymap.bindings()` reproduces the behavior without a table.

### Masked (secret) text input

`TextInputState::with_mask(TextInputMask)` (or `set_mask`) turns any text input,
including one inside `TextInputBoxComponent` and its form-field chrome, into a
secret field for API keys and passwords:

* `TextInputMask::bullets()` / `Mask(char)` paints one glyph per grapheme
  (default `•`); wrapping, layout height, cursor and click mapping use the glyph
  count, never the secret's own display width. Newlines are masked too.
* `TextInputMask::Hidden` paints nothing; a focused field shows only its cursor.
* Selection is disabled (shift keys, select-all bindings, drag and multi-click),
  so nothing can be copied out. Word and hard-line motions and deletions span
  the whole secret so the cursor does not reveal its structure.
* `Debug` prints `<redacted>` and `snapshot()` records no text or cursor.
* `wipe()` and dropping a masked state wipe the text and its undo snapshots.

`TextInputPolicy::secret_field()` is a single-row preset where Enter submits and
only click-to-cursor is enabled. Read the value with `state.buffer().text()`,
then call `wipe()`.

```rust
use std::cell::RefCell;

use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::text_input::{TextInputMask, TextInputPolicy, TextInputState};
use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};

let state = RefCell::new(
    TextInputState::new(TextEditBuffer::new()).with_mask(TextInputMask::bullets()),
);
let field = TextInputBoxComponent::new("api-key", TextInputPolicy::secret_field(), &state)
    .label("API key")
    .policy(TextInputBoxPolicy::labeled_field().focused(true));
```

### Ephemeral control rebuild snapshots

Interactive native states expose `snapshot() -> serde_json::Value` and
`restore_snapshot(&Value) -> Result<(), String>`. These JSON values are opaque,
in-memory rebuild state, not stable wire formats or durable schemas. A snapshot
retains selection and private cursor/hover/press state; dropdown snapshots also
retain the open list and its pending option independently of the committed
value.
Applications keep these snapshots per view, restore them into caller-owned
state,
and then reapply canonical values and current keyboard-focus flags. Restore does
not clamp indices against item collections; callers still own item
reconciliation.
Malformed snapshots leave state unchanged. Restore is bounded to 32 nesting
levels,
16,384 JSON nodes and 256 KiB of string/key data. A larger native state can be
captured but cannot be restored through this bounded API.

Text-input snapshots retain text, caret, selection, viewport/scroll state and
active
mouse selection. Derived wrap layouts and editor undo/redo history are not
included.
Multi-click timing is restored from a bounded relative age, not a serialized
clock
identity. Snapshot APIs are available with each control's existing feature;
there is
no additional feature a caller must enable. `CheckboxState::interaction()` and
`set_focused(bool)` expose focus without making its private state fields public.
