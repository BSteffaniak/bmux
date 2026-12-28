# bmux_shader_control

The part of a window's shaders that needs neither a window nor a GPU:

- [`ShaderConfiguration`] is `[bterm.shaders]`.
- [`Library`] reads shaders on a thread of its own, watches their files and keeps the last version
  that worked.
- [`Control`] puts the stacks of the theme, the configuration and the running session on top of
  each other, answers commands, and says what is active.
- [`Timeline`] and [`Motion`] keep the clock of the uniforms and say when the next frame is due.
