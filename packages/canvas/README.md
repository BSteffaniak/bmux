# bmux_canvas

An owned, pure-Rust implementation of the HTML Canvas 2D rendering context model
(`CanvasRenderingContext2D`, `Path2D`, `CanvasGradient`, `CanvasPattern`,
`ImageData`, `TextMetrics`): the drawing state machine, without script bindings.
Geometry is rasterized by `bmux_raster::path`, colours and fonts are parsed by
`bmux_css`, and text is shaped and outlined by `bmux_fonts`.
