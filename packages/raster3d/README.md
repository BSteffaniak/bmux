# bmux_raster3d

3D scenes in a terminal, a window or a browser. A program says what there is to
see and from where; how it is drawn and shown is chosen for the display each
frame is painted for, and can be said by the program or the user instead.

```rust
let mut raster = Raster3d::new();
let cube = MeshRef::new(Mesh::cuboid(low, high, Rgb::WHITE));

// In a paint:
raster.paint(cx, area, &camera, &Environment::DEFAULT, |scene, _cx| {
    scene.draw(&cube, &Instance::IDENTITY);
})?;
```

- **The display** is what the presenter's owner declared
  (`PictureCapabilities::with_display`, `Terminal::set_display`). A frame of
  which nothing is declared, as in a test, gets the reference: the CPU, half
  blocks, every colour, the same bits on every machine.
- **The settings** are the program's (`Raster3d::builder`), then those installed
  for the process (`install_settings`), else `[rendering.raster3d]` of the user's
  configuration (feature `user-config`).
- **A GPU** (feature `gpu`) draws where the window shares its own or somebody
  asks for one. No driver is loaded otherwise.
- `Raster3d::report` says what was chosen and why.

`bmux_cli`, servers and simulations do not use this crate, which links GPU
drivers by default: they have `bmux_tui_components::raster3d`.
