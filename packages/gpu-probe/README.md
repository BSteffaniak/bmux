# bmux-gpu-probe

Prints the machine's GPU adapters as JSON lines (`bmux_render_policy::ProbeLine`)
for `bmux render backends`. With `--check` it also draws and computes a known
pattern on each adapter and says whether the result was right. `--without=nvidia`
(`amd`, `intel`) leaves that vendor's drivers unloaded on Linux.

It is a program of its own so that `bmux`, its server and its plugins never link
wgpu or load a graphics driver, and so that a driver that crashes takes down only
the listing. `bmux` runs the one installed beside its own executable.
