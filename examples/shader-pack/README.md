# Example shader pack

Two shaders for bterm that install and update like a plugin: `dusk`, a warm evening light, and
`paper`, a sheet the text is printed on. Both were written for this example and are under the
Mozilla Public License 2.0 (`LICENSE`).

A pack is a folder with a `plugin.toml`, which says whose it is, and a folder `shaders`, laid out like
`~/.config/bmux/shaders`. It has no program code. Publish it in a repository of your own:

```sh
bmux plugin repository key my-plugins.key
bmux plugin repository publish ./repository --resources examples/shader-pack \
  --name "My shaders" --publisher "Me" --key my-plugins.key
```

Every shader is checked first, and nothing is written when one is broken. Then:

```sh
bmux plugin repository add ./repository
bmux plugin install example.shader_pack
bmux shaders use dusk
```
