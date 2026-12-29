# bmux_shader_graph

Draws the shader packages of `bmux_render_shaders` over a picture, on a wgpu device.

- [`Program`] is a package's pipelines and textures. [`Compiler`] builds them on a thread of its
  own, so that no frame waits for a driver.
- [`Graph`] records a frame: the chains of the panes first, then the window's, each a list of
  effects that read what the one before drew. It owns the textures in between and what shaders
  keep from frame to frame.

The caller draws the picture and says what changed. The graph works out how much of each chain
has to be drawn again: nothing for an effect whose picture and uniforms are as they were, the
surroundings of what changed for shaders that declare how far they reach, everything otherwise.
It works that out for each pass: in a shader that moves, passes that stand still keep their
picture, and only those that move are drawn. After a while an effect's parameters are built into
its passes, which then need less time.

[`bench`] measures shaders on this machine's GPU:
`cargo run --release -p bmux_shader_graph --example bench_shaders -- crt amber --passes`.

There is nothing about terminals in here: a target is a rectangle with a number.
