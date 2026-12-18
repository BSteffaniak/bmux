# TUI Components Layout Playground

Geometry and layout examples for `bmux_tui_components`, including core
`Surface`/`Column`/`Row` composition, pane bounds, modal placement, hit regions,
and resize bounds. Components resolve explicit constraints to authoritative
`LayoutNode` trees; painting and interaction use the same local placements,
translations, and clips instead of recomputing terminal geometry.

Run interactively:

```sh
cargo run -p bmux_tui_components_layout_playground
```

An interactive `PanelLayout` (resize, minimize, maximize, close, drag titles to
swap, dock or stack panels, `ctrl+w` keys):

```sh
cargo run -p bmux_tui_components_layout_playground --bin panels
```
