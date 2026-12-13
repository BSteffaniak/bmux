# bmux_config_composition

Deterministic, bounded configuration capture and composition for BMUX and the
tools built on it.

* **Capture** reads configuration layers (files, explicit values, optional XDG
  user configuration) under an explicit load context, with resource bounds,
  symlink and boundary policies, and no implicit project scans.
* **Composition** merges captured documents in layer order without touching the
  filesystem, and resolves typed profile inheritance with cycle detection.
* **Diagnostics** locate failures without revealing configuration contents:
  syntax errors carry a line and column, decode errors carry the key path,
  origin and serde category, and any path maps back to its nearest source.
  `Debug` and `Display` redact values and captured bytes.

```rust
use bmux_config_composition::{Layer, LoadContext, Loader, Requirement, TomlCodec};

let context = LoadContext::new(std::env::current_dir()?, std::env::vars().collect())?;
let settings: Settings = Loader::builder()
    .layer("global", Layer::File { path: global, requirement: Requirement::Optional })
    .layer("repository", Layer::File { path: local, requirement: Requirement::Optional })
    .build()?
    .capture(&context)?
    .resolve(&TomlCodec)?
    .decode()?;
```

Fallible operations return structured `ErrorKind` codes rather than raw parser
errors. See the crate documentation for ordering, authority, resource bounds and
platform security contracts.
