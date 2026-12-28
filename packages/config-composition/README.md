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
* **Live configuration** follows the files while the program runs: numbered
  immutable snapshots behind a cheap handle, published only when the whole
  configuration is valid.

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

## Follow the files in a running program

`Reloader` finds changes and publishes them; `Live` is what the rest of the
program holds.

```rust
use bmux_config_composition::{Layered, Reload, ReloadRules, Reloader, Timing};

// Undeclared settings need a restart. Declare what the program takes while it runs.
let rules = ReloadRules::new()
    .with(&["ui"], Reload::Live)
    .with(&["ui", "renderer"], Reload::Restart)
    .with(&["state", "readable_profiles"], Reload::Live);

// The same loader and explicit context as for a single load.
let source = Layered::<Settings>::new(loader, context, rules)
    .check(|settings| settings.validate());

// Invalid at the start: nothing runs yet that could be kept, so the program decides.
let reloader = Reloader::open(source, Timing::default())?;
let live = reloader.live();
let _watcher = reloader.watch()?; // a thread that stops when this is dropped
```

Read through the handle wherever a setting is used, and keep one snapshot for
one piece of work, so that all of it sees the same settings:

```rust
let settings = live.current(); // no disk access, no parsing
if settings.state.readable_profiles.contains(profile) { /* ... */ }
```

Wait where a change needs work. This runs in any async runtime, and
`changed_within` does the same for a thread:

```rust
let mut changes = live.subscribe();
loop {
    tokio::select! {
        update = changes.changed() => {
            if let Some(problem) = &update.problem {
                notice(problem); // "/home/me/app.toml:3:1: ui.size: expected u8"
            } else if update.is_new {
                apply(&update.snapshot);
                for setting in update.snapshot.awaiting_restart() {
                    notice(format!("{} needs a restart", dotted(setting)));
                }
            }
        }
        // ...
    }
}
```

What a program can rely on:

* **The same sources.** Exactly the paths of the last capture are looked at,
  also those where nothing was. No new place is searched, and the environment
  and working directory stay those of the `LoadContext`.
* **All or nothing.** A capture, composition, decode or check that fails
  publishes nothing. The last good snapshot stays, and `Update::problem` names
  the file, line and key, never the value. There is no fall back to defaults.
* **Writes are gathered.** A reading waits until the paths were quiet for
  `Timing::quiet`, at most `Timing::gather`. A program that changed a file
  itself calls `Watcher::read_now` and then knows what came of it.
* **A link that leads nowhere is not an absent file.** `Observation::dangling`
  names it, so a source can keep what it has instead of composing without it.
* **Settings that need a restart keep their running value** in every snapshot
  and are listed in `awaiting_restart` until the program restarts or the change
  is taken back.
* **Changes are found by looking** at the metadata of the watched paths every
  `Timing::interval`. That works on every filesystem and needs no privileges.
* **The system can tell instead.** `Reloader::watch_told` rests until something
  that hears of changes wakes it, such as `bmux_path_watch`, and otherwise looks
  only every 30 seconds. Looking still decides what changed. While that says it
  does not hear of every change (network file systems, unreadable directories),
  the looks go on as above.

A program with sources of its own implements `LiveSource` instead of using
`Layered`: `read` returns the composed document and the `WatchSet` of what it
read. A program with its own event loop calls `Reloader::poll` instead of
starting the thread, which also makes tests independent of the clock.
`Live::fixed` gives code that takes a handle a configuration that never changes.
