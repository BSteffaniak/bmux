# Hello plugin: one implementation, two packages

`src/lib.rs` implements `Plugin` with one BPDL command (`hello --name <who>`)
and calls `bmux_plugin_sdk::plugin!(Hello)`. `plugin_definition()` is inert
metadata plus a fresh scoped factory; bundled registration calls that same
function. Packaging never changes plugin behavior: the crate exports its
dynamic entry only when the packager builds it with `--cfg bmux_plugin_dylib`
and the `dynamic-backend` role feature.

Dynamic packaging uses the shared packager from the repository root:

```sh
python3 scripts/package-plugin.py \
  --implementation-manifest examples/hello-plugin/Cargo.toml \
  --component backend --build
```

The packager builds the crate itself with `cargo rustc --crate-type cdylib`
in its own workspace and a target directory reserved for dylib builds; no
wrapper crate is generated, and the SDK is the one the crate's dependency
graph resolves. Add `--install-root <directory>` to publish an immutable
artifact whose sidecar `plugin.toml` is the manifest embedded in the library
(generated from the BPDL package). Add `--output <directory>` for a
`packaging.json` receipt recording the SDK source, features and library. Run
build commands in the repository's Nix development environment. Python 3.11+
is needed.
The packager uses Cargo's reported library path, including cross-target
`.dll`, `.so`, or `.dylib` names, rather than guessing a host filename.
Durable installation currently supports POSIX hosts only; Windows hosts fail
explicitly before publication (cross-building a Windows artifact is still
supported). Repeat `--feature` to select implementation features explicitly.

Only the requested component role is advertised. Install directories separate
logical ID, component, library hash and declaration hash. `artifact.json`
names the observed library/declaration; it is not proof of compatibility, a
credential, or permission to activate. The published declaration is the
artifact's embedded manifest, byte for byte, never a separately supplied or
rewritten file. Installation does not overwrite older artifacts or active
runtime selection. A loader must explicitly support this shared v2 descriptor
and layout.

The byte hash is the installed artifact identity. Publication loads the
explicitly
selected trusted native library for inert descriptor metadata discovery (never
creates an instance), requires scoped streaming/host-service/live-cancellation
capabilities including activation registrations, and verifies logical ID,
version, component, declaration and required
capabilities before copying bytes. Native loading is not a sandbox; do not use
installation to inspect untrusted code. Cross-compiled artifacts must be
installed
on a host that can load that artifact.

`python3 scripts/package-plugin.py --discover-root <directory>` inventories all
installed candidates with hash and metadata consistency checks, without loading
code or choosing a winner. The receipt retains complete observed shared
metadata,
including contracts and required capabilities. Host runtime discovery still
needs
to consume this layout; no legacy runtime declaration is reinterpreted.

`--artifact-id` supplies an optional build label retained in the artifact bytes;
it is not a descriptor credential or a substitute for the byte hash. Defaults to
a fresh UUID.
