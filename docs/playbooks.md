# Playbook System Reference

Playbooks are headless, scriptable bmux sessions. A playbook defines a sequence
of actions (create sessions, send keystrokes, assert screen content) that bmux
executes against an ephemeral sandbox server and reports pass/fail results as
structured JSON.

**Primary use cases:**

- LLM-driven validation: generate playbooks from bug descriptions, run them to
  reproduce and verify fixes without manual screen recordings.
- CI regression tests: deterministic, repeatable terminal interaction tests.
- Recording conversion: turn a captured bmux session into a re-runnable test.

For an agent driving a single program interactively, with a settled report
after every action, see [Driving Terminal Programs](agent-driving.md)
(`bmux drive`).

**Execution model:** By default, `bmux playbook run` spawns an isolated sandbox
server in a temp directory, executes all steps, reports results, and tears down
the server. Use `--target-server` to run against a live server instead.

**Two input formats** parse into the same internal representation:

| Format            | Extension        | Typical use                             |
| ----------------- | ---------------- | --------------------------------------- |
| Line-oriented DSL | `.dsl` or stdin  | Quick authoring, LLM generation, piping |
| TOML              | `.playbook.toml` | Structured config, version control      |

---

## Declared application inputs

Use `@resource APP=relative/file.py` to bind an environment name to a file
resolved relative to the declaring playbook (including included playbooks).
Managed approval hashes and freezes resource bytes with the script/include
closure. Resource paths cannot be absolute, contain traversal, or cross the
allowed root; managed freezing rejects symlinks and shares the closure's file
and byte budgets. Resources are not parsed as DSL. Repeated resource references
share frozen bytes; a resource cannot double as an included script.

Use `@env-from APP_API_KEY OPTIONAL_SETTING` to import selected host environment
names only at execution. Missing names remain unset. Names, not values, are
stored in parsed configuration and approval inputs. Managed preparation captures
the declared values from its owner's launch environment in memory and forwards
them only to the real runner; the protocol probe gets no application inputs.
A clean sandbox still receives declared imports. Literal `@env` values and
resource names cannot conflict with imports. Runtime/configuration and
interpreter-selector names are rejected; at most 32 names and 64 KiB of imported
values are allowed. Never put credential values into scripts or `@env` entries.
Approved applications can read their imports; this is not a secret-store API.

Equivalent TOML declarations under `[playbook]`:

```toml
[playbook]
env_from = ["APP_API_KEY"]

[playbook.resources]
APP = "application.py"
```

## CLI Commands

### `bmux playbook run`

Run a playbook and report results.

```
bmux playbook run <source> [flags]
```

| Argument/Flag            | Type   | Default  | Description                                      |
| ------------------------ | ------ | -------- | ------------------------------------------------ |
| `<source>`               | string | required | Path to playbook file, or `-` for stdin          |
| `--json`                 | bool   | false    | Output results as JSON to stdout                 |
| `--interactive`          | bool   | false    | Pause before each step for interactive control   |
| `--target-server`        | bool   | false    | Run against the live server instead of a sandbox |
| `--record`               | bool   | false    | Record the execution (overrides playbook config) |
| `--export-gif <path>`    | string | none     | Export recording as GIF (implies `--record`)     |
| `--viewport <COLSxROWS>` | string | none     | Override viewport dimensions (e.g. `120x40`)     |
| `--timeout <secs>`       | u64    | none     | Override max playbook timeout in seconds         |
| `--shell <path>`         | string | none     | Override shell binary                            |
| `--var KEY=VALUE`        | string | none     | Define a variable (repeatable, overrides `@var`) |
| `--verbose` / `-v`       | bool   | false    | Print step-by-step progress to stderr            |

Note: global recording auto-export settings (`recording.auto_export` or
`--recording-auto-export`) do not auto-export playbook recordings. Use
`--export-gif <path>` for playbook runs.

For production attach rendering bugs, a DSL playbook can opt into the real
attach
runtime and copy a specific bmux config into the sandbox:

```dsl
@driver real-attach
@sandbox-config /path/to/bmux.toml
@record true
@render-trace true
```

This keeps server/runtime directories isolated while loading the provided config
and exercising the production attach renderer.
`scripts/repro-decoration-flicker.sh`
wraps this flow for decoration flicker investigations.

**Exit codes:** `0` = all steps passed, `1` = one or more steps failed or error.

**Stdin example:**

```sh
echo 'new-session\nsend-keys keys="echo hi\\r"\nwait-for pattern="hi"' | bmux playbook run - --json
```

**Interactive live tour:**

Use `--interactive` from a real terminal (TTY) to enter a full-screen live tour
that continuously renders pane output while the playbook runs.

The tour starts paused so you can immediately choose step-by-step (`n`) or
switch to live mode (`c` / `l`).

- `space`: pause/resume live playback
- `n`: single-step one playbook step (when paused)
- `c` / `l`: return to live running mode
- `:<dsl>`: run an ad-hoc DSL action at step boundaries
- `q`: abort run (remaining scheduled steps are marked skipped)
- `?`: show control help in the status line

If stdin/stdout are not TTYs (for example piped input in CI), `--interactive`
automatically falls back to the line-prompt controls.

### `bmux playbook validate`

Parse and validate a playbook without executing it.

```
bmux playbook validate <source> [--json]
```

Returns validation errors (missing `new-session` as first step, unknown actions,
etc.).

### `bmux playbook dry-run`

Parse, validate, and print the execution plan without running.

```
bmux playbook dry-run <source> [--json]
```

| Argument/Flag | Type   | Default  | Description                             |
| ------------- | ------ | -------- | --------------------------------------- |
| `<source>`    | string | required | Path to playbook file, or `-` for stdin |
| `--json`      | bool   | false    | Output as structured JSON               |

**Exit codes:** `0` = playbook is valid, `1` = validation errors found.

**JSON output:**

```json
{
  "valid": true,
  "config": {
    "name": "my-test",
    "viewport": "80x24",
    "shell": "sh",
    "timeout_ms": 30000,
    "env_mode": "default",
    "record": false
  },
  "steps": [
    { "index": 0, "action": "new-session", "dsl": "new-session" },
    { "index": 1, "action": "send-keys", "dsl": "send-keys keys='echo hi\\r'" },
    { "index": 2, "action": "wait-for", "dsl": "wait-for pattern='hi'" }
  ],
  "step_count": 3,
  "errors": []
}
```

Each step's `dsl` field contains the round-trip DSL serialization of the action,
which is valid DSL syntax that can be copy-pasted.

### `bmux playbook diff`

Compare results from two playbook runs. Produces a structured diff covering
step status changes, screen text differences, timing comparison, and failure
capture comparison.

```
bmux playbook diff <left.json> <right.json> [flags]
```

| Argument/Flag              | Type   | Default  | Description                                      |
| -------------------------- | ------ | -------- | ------------------------------------------------ |
| `<left.json>`              | string | required | Path to baseline/left playbook result JSON       |
| `<right.json>`             | string | required | Path to new/right playbook result JSON           |
| `--json`                   | bool   | false    | Output diff as structured JSON                   |
| `--timing-threshold <pct>` | u64    | 50       | Flag steps that slowed by more than this percent |

**Exit codes:** `0` = no changes detected, `1` = changes or regressions found.

**JSON output includes:**

- `summary` -- outcome change, step/snapshot counts, total timing delta
- `step_diffs` -- per-step status changes, timing deltas, detail/expected/actual on failures
- `snapshot_diffs` -- per-snapshot pane text diffs (unified diff format via Myers algorithm)
- `failure_capture_diffs` -- screen state diffs from auto-snapshots on failure
- `timing_regressions` -- steps that exceeded the timing threshold

**Usage pattern for before/after verification:**

```sh
# Run before fix
bmux playbook run --json test.dsl > before.json
# Apply fix...
bmux playbook run --json test.dsl > after.json
# Compare
bmux playbook diff --json before.json after.json
```

### `bmux playbook cleanup`

Clean up sandbox temp directories from previous playbook runs. Useful
after SIGKILL or crashes that prevent normal cleanup.

This command now uses the shared sandbox cleanup engine with `source=playbook`
under the hood, so behavior stays aligned with `bmux sandbox cleanup`.

```
bmux playbook cleanup [--dry-run] [--json]
```

| Flag        | Type | Default | Description                         |
| ----------- | ---- | ------- | ----------------------------------- |
| `--dry-run` | bool | false   | List orphaned dirs without deleting |
| `--json`    | bool | false   | Output as JSON                      |

For advanced filters (for example `--older-than` or `--failed-only`), use:

```sh
bmux sandbox cleanup --source playbook [flags]
```

### `bmux playbook interactive`

Start an interactive playbook session with a socket for agent control.

```
bmux playbook interactive [flags]
```

| Flag                     | Type   | Default        | Description          |
| ------------------------ | ------ | -------------- | -------------------- |
| `--socket <path>`        | string | auto           | Socket path override |
| `--record`               | bool   | false          | Record the session   |
| `--viewport <COLSxROWS>` | string | `80x24`        | Viewport dimensions  |
| `--shell <path>`         | string | system default | Shell binary         |
| `--timeout <secs>`       | u64    | no limit       | Max session lifetime |

See [Interactive Mode Protocol](#interactive-mode-protocol) for the wire format.

### `bmux playbook from-recording`

Generate a playbook from an existing recording.

```
bmux playbook from-recording <recording-id-or-name> [--output <path>]
```

If `--output` is omitted, writes to stdout. The generated playbook makes the
recorded panes, types what was typed, waits for the recorded output with
`wait-for`, and checks it with `assert-screen`. What the playbook cannot do is
said on stderr and in `# warning:` comments at its top; the exit status is 0 all
the same. A playbook holds what was typed, so only you can read the file that
`--output` writes (on Windows, it has the access of its folder).
See [Recording to Playbook Conversion](#recording-to-playbook-conversion).

---

## DSL Format

Each line is one of:

| Line type          | Prefix      | Example                      |
| ------------------ | ----------- | ---------------------------- |
| Blank / whitespace | (empty)     | Ignored                      |
| Comment            | `#`         | `# this is a comment`        |
| Config directive   | `@`         | `@viewport cols=80 rows=24`  |
| Action             | action name | `send-keys keys='echo hi\r'` |

### Argument Format

Actions and directives use `key=value` pairs separated by whitespace:

```
action-name key1=value1 key2='value with spaces' key3="also quoted"
```

**Quoting rules:**

| Form          | Example             | Notes                         |
| ------------- | ------------------- | ----------------------------- |
| Bare          | `key=value`         | Terminated by next whitespace |
| Single-quoted | `key='hello world'` | Supports C-style escapes      |
| Double-quoted | `key="hello world"` | Supports C-style escapes      |

**C-style escape sequences** (inside quoted values and `send-keys keys=`):

| Escape | Byte   | Name                 |
| ------ | ------ | -------------------- |
| `\r`   | `0x0D` | Carriage return      |
| `\n`   | `0x0A` | Line feed            |
| `\t`   | `0x09` | Tab                  |
| `\0`   | `0x00` | Null                 |
| `\a`   | `0x07` | Bell                 |
| `\b`   | `0x08` | Backspace            |
| `\e`   | `0x1B` | Escape (ESC)         |
| `\\`   | `0x5C` | Literal backslash    |
| `\'`   | `0x27` | Literal single quote |
| `\"`   | `0x22` | Literal double quote |
| `\xNN` | `0xNN` | Arbitrary hex byte   |

---

## Config Directives

Directives set playbook-wide configuration. They must appear before any action
lines (or be interspersed; order relative to actions does not matter since
directives are processed in a first pass).

| Directive         | Syntax                                           | Default                | Description                                                                                                                                                                        |
| ----------------- | ------------------------------------------------ | ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `@viewport`       | `@viewport cols=<u16> rows=<u16>`                | `80x24`                | Terminal viewport dimensions                                                                                                                                                       |
| `@driver`         | `@driver sandbox\|real-attach\|attach-sim`       | `sandbox`              | Execution backend; `real-attach` runs the production attach runtime against a headless terminal adapter; `attach-sim` runs deterministic attach UI simulation without a server/PTY |
| `@shell`          | `@shell <path>`                                  | system default         | Shell binary for the sandbox                                                                                                                                                       |
| `@input-profile`  | `@input-profile vim\|tmux_compat\|zellij_compat` | product default        | Select a built-in input profile inside the generated sandbox; TOML uses `playbook.input_profile`. Cannot combine with custom sandbox-config.                                       |
| `@timeout`        | `@timeout <ms>`                                  | `30000`                | Max playbook execution time in milliseconds                                                                                                                                        |
| `@record`         | `@record true\|false`                            | `false`                | Enable recording of the execution                                                                                                                                                  |
| `@render-trace`   | `@render-trace true\|false`                      | `false`                | Enable per-step normalized render summaries                                                                                                                                        |
| `@sandbox-config` | `@sandbox-config <path>`                         | generated              | Copy this bmux config file into the sandbox config dir instead of generating the deterministic typed-service baseline config                                                       |
| `@name`           | `@name <string>`                                 | none                   | Playbook name (included in JSON output)                                                                                                                                            |
| `@description`    | `@description <string>`                          | none                   | Playbook description                                                                                                                                                               |
| `@plugin`         | `@plugin enable=<id>` or `@plugin disable=<id>`  | typed-service baseline | Enable additional plugins or disable optional plugins                                                                                                                              |
| `@var`            | `@var NAME=VALUE`                                | none                   | Define a static variable for `${NAME}` substitution                                                                                                                                |
| `@env`            | `@env NAME=VALUE`                                | none                   | Set an environment variable in the sandbox process                                                                                                                                 |
| `@env-mode`       | `@env-mode inherit\|clean`                       | `inherit`              | Sandbox environment isolation mode                                                                                                                                                 |
| `@include`        | `@include <path>`                                | none                   | Include another playbook file (recursive, max depth 10)                                                                                                                            |

### Environment Modes

| Mode      | Behavior                                                                                                                                                                                                                      |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `inherit` | Sandbox inherits the full parent environment, then overlays deterministic defaults for `TERM` (`xterm-256color`), `LANG` (`C.UTF-8`), `LC_ALL` (`C.UTF-8`), and `HOME` (sandbox temp dir). `@env` entries are applied on top. |
| `clean`   | Sandbox starts with an empty environment. Only `PATH`, `USER`, and `SHELL` are inherited from the parent. All other variables use deterministic defaults or explicit `@env` entries.                                          |

**Resolution chain:** `@env-mode` in playbook (if set) >
`BMUX_PLAYBOOK_ENV_MODE`
environment variable (if set) > `inherit`.

---

## Actions Reference

### Real Attach Runtime Driver

Use `@driver real-attach` for performance/runtime scenarios that should exercise
the same attach loop as the interactive app. The driver still uses the normal
sandbox or target server setup, but after `new-session` it starts the production
attach runtime with a headless terminal adapter. Playbook actions can continue
to
use setup-oriented service calls, while the real attach loop receives server
pushes, drains pane output, renders frames, writes to the terminal adapter, and
emits normal `bmux.perf` recording telemetry.

This is the preferred driver for perf audits that use `--require-perf-events`.
Use `@driver sandbox` for deterministic API/render-summary tests and
`@driver attach-sim` for pure UI reducer tests.

#### Mouse input in a real attach

`locate` and `terminal-event` (described under the attach simulation below)
also run with `@driver real-attach`. `locate` finds text in the owned attach's
latest rendered frame and defines `${id.start_col}`, `${id.center_col}`,
`${id.end_col}` and `${id.row}` (zero-based cells, one per character).
`terminal-event kind=mouse` delivers the mouse event a terminal's input reader
decodes from an SGR report (`ESC [ < b ; x ; y M` or `m`) to the attach loop,
acknowledged like `send-attach` input. Phases are `down`, `drag` (motion with
the button held), `up`, `move`, and `scroll-up|down|left|right`; `down`,
`drag` and `up` need `button=left|right|middle`. A drag is a `down`, one or
more `drag` events and an `up`:

```text
@driver real-attach
locate id='from' text='<active:gamma>'
locate id='to' text='<idle:alpha>'
terminal-event kind=mouse phase=down button=left col='${from.center_col}' row='${from.row}'
terminal-event kind=mouse phase=drag button=left col='${to.start_col}' row='${to.row}'
terminal-event kind=mouse phase=up button=left col='${to.start_col}' row='${to.row}'
```

### Deterministic Attach Simulation

Use `@driver attach-sim` for lightweight attach UI tests that do not start a
server or PTY. The driver feeds normalized terminal events into the same attach
UI reducer used by production, applies effects to fake state, and renders with
the real status-line renderer.

```text
@driver attach-sim
@viewport cols=100 rows=24

seed-window-list names='one,two,three' active='one'
render
assert-rendered contains='1:one'

locate id='one' text='1:one'
locate id='three' text='3:three'

terminal-event kind=mouse phase=down button=left col='${one.center_col}' row='${one.row}'
terminal-event kind=mouse phase=move button=left col='${three.end_col}' row='${three.row}'
terminal-event kind=mouse phase=up button=left col='${three.end_col}' row='${three.row}'

assert-effect operation='move-tab'
assert-state path='windows.names' equals='["two","three","one"]'
```

Supported attach-sim actions:

| Action             | Purpose                                                                                                                                                                                                                       |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `seed-window-list` | Seed fake windows: `names='one,two' active='one'`                                                                                                                                                                             |
| `seed-pane-text`   | Seed fake focused-pane text for scrollback/selection scenarios: `lines='one\|two' cursor_row=2 cursor_col=1`                                                                                                                  |
| `seed-pane-layout` | Seed fake pane layout for mouse/layout scenarios, currently `split='vertical'` or `split='floating'`                                                                                                                          |
| `set-config`       | Set a driver-supported simulation config key. Removed legacy presentation keys such as `appearance.status_position` are rejected by normal config loading.                                                                    |
| `render`           | Re-render fake attach status UI                                                                                                                                                                                               |
| `snapshot`         | Capture the current attach-sim render in the playbook result snapshots                                                                                                                                                        |
| `locate`           | Locate rendered text and define `${id.start_col}`, `${id.center_col}`, `${id.end_col}`, `${id.row}` (also with `@driver real-attach`)                                                                                         |
| `terminal-event`   | Send normalized terminal input; currently mouse events are supported (also with `@driver real-attach`)                                                                                                                        |
| `send-attach`      | Send an attach key chord through the attach keybinding processor in simulation                                                                                                                                                |
| `assert-rendered`  | Assert rendered output contains or matches text                                                                                                                                                                               |
| `assert-effect`    | Assert an effect such as `move-tab`, `resize-pane`, `focus-pane`, `move-floating-pane`, or `resize-floating-pane` was emitted                                                                                                 |
| `assert-no-effect` | Assert an effect was not emitted                                                                                                                                                                                              |
| `assert-state`     | Assert fake state; currently supports `windows.names`, `windows.active_name`, `scrollback.active`, `scrollback.cursor`, `selection.active`, `selection.text`, `help_overlay.open`, `help_overlay.scroll`, and `prompt.active` |

This driver is intentionally generic around terminal events, rendering,
effects, and state assertions. Feature fixtures are allowed, but the input and
assertion primitives should remain reusable for future attach UI behavior.

When adding attach-sim coverage for another UI feature, prefer this pattern:

1. Put production behavior behind a reducer/effect path that accepts normalized
   terminal input and explicit geometry/config.
2. Extend the simulation harness fake state only enough to execute those effects.
3. Add generic actions or assertions only when the new behavior needs reusable
   terminal/render/effect/state vocabulary.
4. Keep feature-specific setup in narrowly named seed/config actions or fixtures,
   not in duplicated test-only UI logic.

### Session Lifecycle

#### `new-session`

Start a session with one tab, and attach to it. Must be the first action in a
sandbox playbook. Panes of the playbook's other steps are those of the tab it shows.

```
new-session [name=<string>]
```

| Arg    | Type   | Required | Default | Description  |
| ------ | ------ | -------- | ------- | ------------ |
| `name` | string | no       | auto    | Session name |

Sets `${SESSION_ID}`, `${SESSION_NAME}`, `${PANE_COUNT}` (=1), `${FOCUSED_PANE}`
(=1).

#### `kill-session`

End a session with everything in it, by name.

```
kill-session name=<string>
```

| Arg    | Type   | Required | Default | Description  |
| ------ | ------ | -------- | ------- | ------------ |
| `name` | string | yes      | -       | Session name |

### Pane Management

#### `split-pane`

Split the current pane.

```
split-pane [direction=vertical|horizontal|v|h] [ratio=<f64>]
```

| Arg         | Type   | Required | Default               | Description                                         |
| ----------- | ------ | -------- | --------------------- | --------------------------------------------------- |
| `direction` | string | no       | `vertical`            | Split direction. `v`/`vertical` or `h`/`horizontal` |
| `ratio`     | f64    | no       | `0.5`                 | Share the split pane keeps, from 0.1 to 0.9         |

Increments `${PANE_COUNT}`.

#### `focus-pane`

Change the focused pane.

```
focus-pane target=<u32>
```

| Arg      | Type | Required | Default | Description                   |
| -------- | ---- | -------- | ------- | ----------------------------- |
| `target` | u32  | yes      | -       | Pane index to focus (1-based) |

Updates `${FOCUSED_PANE}`.

#### `close-pane`

Close a pane.

```
close-pane [target=<u32>]
```

| Arg      | Type | Required | Default      | Description                   |
| -------- | ---- | -------- | ------------ | ----------------------------- |
| `target` | u32  | no       | focused pane | Pane index to close (1-based) |

Decrements `${PANE_COUNT}`.

### Input

#### `send-keys`

Send input bytes to a pane. This is the primary way to type commands.

```
send-keys keys=<escaped-string> [pane=<u32>]
```

| Arg    | Type   | Required | Default      | Description                                                                 |
| ------ | ------ | -------- | ------------ | --------------------------------------------------------------------------- |
| `keys` | string | yes      | -            | Input bytes with C-style escapes. Use `\r` for Enter.                       |
| `pane` | u32    | no       | focused pane | Target pane index (1-based). Uses `PaneDirectInput` for race-free delivery. |

**Examples:**

```
send-keys keys='echo hello\r'
send-keys keys='ls -la\r' pane=2
send-keys keys='\x03'                  # Ctrl+C
send-keys keys='\e[A'                  # Up arrow
```

#### `send-bytes`

Send raw bytes specified as a hex string.

```
send-bytes hex=<hex-string>
```

| Arg   | Type   | Required | Default | Description                                       |
| ----- | ------ | -------- | ------- | ------------------------------------------------- |
| `hex` | string | yes      | -       | Hex-encoded bytes (e.g. `1b5b41` for ESC `[` `A`) |

#### `send-attach`

Send a key chord through the attach keybinding runtime (same path as interactive
attach mode). Use this for UI-mode behaviors like scrollback/copy-mode,
keybinding-driven pane focus, and runtime/plugin commands.

```
send-attach key=<chord>
```

| Arg   | Type   | Required | Default | Description                                    |
| ----- | ------ | -------- | ------- | ---------------------------------------------- |
| `key` | string | yes      | -       | Key chord string (e.g. `ctrl+a [`, `k`, `esc`) |

#### `prefix-key`

Compatibility alias that sends the prefix key (`keybindings.prefix`, `Ctrl-A` by
default) plus one key via `send-attach`.

```
prefix-key key=<char>
```

| Arg   | Type | Required | Default | Description                               |
| ----- | ---- | -------- | ------- | ----------------------------------------- |
| `key` | char | yes      | -       | Single character to send after the prefix |

Do not mix attach UI-mode entry with `send-keys` for follow-up navigation keys.
`send-keys` writes bytes to the pane shell; `send-attach` runs attach key
handling.
In scrollback, as in an interactive attach, keys without a binding are kept from
the shell: leave it (`send-attach key='esc'`) before typing with `send-attach`.

```
# Bad: enters scrollback, then types into shell
prefix-key key='['
send-keys keys='k\r'

# Good: all UI-mode keys use attach path
send-attach key='ctrl+a ['
send-attach key='k'
send-attach key='enter'
```

### Synchronization

#### `wait-for`

Poll the screen until a regex pattern matches. This is the primary
synchronization mechanism -- use it after `send-keys` to wait for output before
proceeding.

```
wait-for pattern=<regex> [pane=<u32>] [timeout=<ms>] [retry=<u32>]
```

| Arg       | Type  | Required | Default      | Description                                |
| --------- | ----- | -------- | ------------ | ------------------------------------------ |
| `pattern` | regex | yes      | -            | Regex pattern to match against screen text |
| `pane`    | u32   | no       | focused pane | Pane index (1-based)                       |
| `timeout` | u64   | no       | `5000`       | Max wait time in milliseconds              |
| `retry`   | u32   | no       | `1`          | Number of attempts (1 = no retry)          |

**Polling behavior:** Exponential backoff starting at 10ms, doubling up to
200ms max (10, 20, 40, 80, 160, 200, 200...). Each poll drains output and
refreshes the screen.

**On timeout:** The step fails with an error message that includes the first
200 characters of the current screen text for debugging.

**Pattern tips:**

- Use `\\d+` to match any sequence of digits (PIDs, line numbers, etc.)
- Use `\\$` to match a literal `$` (common in shell prompts)
- The pattern is tested against the full visible screen text of the target pane.

#### `sleep`

Pause execution for a fixed duration. Prefer `wait-for` when possible.

```
sleep ms=<u64>
```

| Arg  | Type | Required | Default | Description              |
| ---- | ---- | -------- | ------- | ------------------------ |
| `ms` | u64  | yes      | -       | Duration in milliseconds |

#### `wait-for-event`

Wait for a server-side event.

```
wait-for-event event=<name> [timeout=<ms>]
```

| Arg       | Type   | Required | Default | Description                   |
| --------- | ------ | -------- | ------- | ----------------------------- |
| `event`   | string | yes      | -       | Event name (exact match)      |
| `timeout` | u64    | no       | `5000`  | Max wait time in milliseconds |

**Supported event names:**

| Event name            | Triggered when                   |
| --------------------- | -------------------------------- |
| `server_started`      | Server finishes startup          |
| `server_stopping`     | Server begins shutdown           |
| `session_created`     | A new session is created         |
| `session_removed`     | A session is destroyed           |
| `client_attached`     | A client attaches to a session   |
| `client_detached`     | A client detaches                |
| `attach_view_changed` | The attached view layout changes |

### Assertions

#### `assert-screen`

Assert conditions on the visible screen text. At least one of `contains`,
`not_contains`, `matches`, `equals`, or `resource` is required.

```
assert-screen [pane=<u32>] [contains=<string>] [not_contains=<string>] [matches=<regex>] [equals=<string>] [resource=<name>]
```

| Arg            | Type   | Required | Default      | Description                                |
| -------------- | ------ | -------- | ------------ | ------------------------------------------ |
| `pane`         | u32    | no       | focused pane | Pane index (1-based)                       |
| `contains`     | string | no       | -            | Substring that must be present             |
| `not_contains` | string | no       | -            | Substring that must NOT be present         |
| `matches`      | regex  | no       | -            | Regex pattern that must match              |
| `equals`       | string | no       | -            | The whole text, with C-style escapes       |
| `resource`     | string | no       | -            | A `@resource` that holds the whole screen  |

Checks are evaluated in this order. All specified checks must pass.

`equals` ignores blanks at the ends of rows and blank rows at the end, which a
terminal does not tell from cells that nothing wrote. `resource` compares size,
cursor, text and styles with a [screen file](#checking-a-screen-exactly).
Both are for screens that are the same in every run, such as those of
[programs with the same output in every run](#programs-with-the-same-output-in-every-run).

**On failure:** The error detail includes the full screen text of the target
pane, allowing the caller to see what was actually on screen.

**Examples:**

```
assert-screen contains='hello world'
assert-screen not_contains='error' pane=1
assert-screen matches='total \\d+ files'
assert-screen contains='success' not_contains='failure'
```

#### `assert-layout`

Assert the number of panes.

```
assert-layout pane_count=<u32>
```

| Arg          | Type | Required | Default | Description              |
| ------------ | ---- | -------- | ------- | ------------------------ |
| `pane_count` | u32  | yes      | -       | Expected number of panes |

#### `assert-cursor`

Assert the cursor position in a pane.

```
assert-cursor [pane=<u32>] row=<u16> col=<u16>
```

| Arg    | Type | Required | Default      | Description                      |
| ------ | ---- | -------- | ------------ | -------------------------------- |
| `pane` | u32  | no       | focused pane | Pane index (1-based)             |
| `row`  | u16  | yes      | -            | Expected cursor row (0-based)    |
| `col`  | u16  | yes      | -            | Expected cursor column (0-based) |

#### `render-mark` / `assert-render`

When `@render-trace true` is enabled, playbooks attach a normalized render
summary to each step result. Use `render-mark` to name the current trace
position, then `assert-render` to verify bounded render work since that mark.
The step summary is derived from normalized pane/cell deltas and does not store
raw ANSI bytes or pane text. Exact trace snapshots use compact semantic ops such
as `full-frame` and `pane-row-segment:<pane>:<row>:<start_col>:<cells>`; the
same
compact format also covers actual attach-render trace ops such as `status-line`,
`help-overlay`, and `extension-ops:<surface>:<regions>:<full_surface>` for
trace-backed
summaries. Trace-backed summaries draw pane rows whole (`pane-row-full`): the
host's terminal writes only the cells that change.

```
@render-trace true
render-mark id='baseline'
sleep ms=10
assert-render since='baseline' max_frames=0 max_rows_emitted=0 max_cells_emitted=0 full_frame=false
```

| Arg                             | Type | Required | Default | Description                                                                                                                                                                                                                                                                                                                                                                                      |
| ------------------------------- | ---- | -------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `since`                         | str  | yes      | -       | Existing `render-mark` ID                                                                                                                                                                                                                                                                                                                                                                        |
| `min_frames`                    | u64  | no       | -       | Minimum observed frames                                                                                                                                                                                                                                                                                                                                                                          |
| `max_frames`                    | u64  | no       | -       | Maximum observed frames                                                                                                                                                                                                                                                                                                                                                                          |
| `full_frame`                    | bool | no       | -       | Whether any full-frame render is allowed/expected                                                                                                                                                                                                                                                                                                                                                |
| `max_full_frame_frames`         | u64  | no       | -       | Maximum full-frame render count                                                                                                                                                                                                                                                                                                                                                                  |
| `max_full_surface_fallbacks`    | u64  | no       | -       | Maximum full-surface fallback count                                                                                                                                                                                                                                                                                                                                                              |
| `max_damage_rects`              | u64  | no       | -       | Maximum damage rect count                                                                                                                                                                                                                                                                                                                                                                        |
| `max_damage_area_cells`         | u64  | no       | -       | Maximum damaged cell area                                                                                                                                                                                                                                                                                                                                                                        |
| `max_rows_emitted`              | u64  | no       | -       | Maximum changed/emitted rows                                                                                                                                                                                                                                                                                                                                                                     |
| `max_row_segments_emitted`      | u64  | no       | -       | Maximum emitted row segment count                                                                                                                                                                                                                                                                                                                                                                |
| `max_cells_emitted`             | u64  | no       | -       | Maximum changed/emitted cells                                                                                                                                                                                                                                                                                                                                                                    |
| `max_frame_bytes`               | u64  | no       | -       | Maximum estimated frame bytes                                                                                                                                                                                                                                                                                                                                                                    |
| `terminal_graphic_transmits`    | u64  | output   | -       | Render summary counter for retained terminal graphic source uploads                                                                                                                                                                                                                                                                                                                              |
| `terminal_graphic_places`       | u64  | output   | -       | Render summary counter for retained terminal graphic placements                                                                                                                                                                                                                                                                                                                                  |
| `terminal_graphic_deletes`      | u64  | output   | -       | Render summary counter for retained terminal graphic deletions                                                                                                                                                                                                                                                                                                                                   |
| `terminal_graphic_bytes`        | u64  | output   | -       | Render summary counter for raw terminal graphic source bytes before protocol encoding                                                                                                                                                                                                                                                                                                            |
| `status_rendered`               | bool | no       | -       | Whether status rendering was observed                                                                                                                                                                                                                                                                                                                                                            |
| `overlay_rendered`              | bool | no       | -       | Whether overlay rendering was observed                                                                                                                                                                                                                                                                                                                                                           |
| `expected_emitted_rows`         | str  | no       | -       | Exact normalized pane rows as `pane:row,pane:row`                                                                                                                                                                                                                                                                                                                                                |
| `expected_emitted_row_segments` | str  | no       | -       | Exact normalized row segments as `pane:row:start_col:cells`                                                                                                                                                                                                                                                                                                                                      |
| `expected_trace_ops`            | str  | no       | -       | Exact semantic trace ops, comma-separated (`full-frame`, `clear-row:row:cells`, `pane-row-full:pane:row:cells`, `pane-row-segment:pane:row:start_col:cells`, `pane-row-cache-skip:pane:row`, `pane-rows-sync-deferred:pane:rows`, `extension-ops:surface:regions:full_surface`, `status-line`, `help-overlay`, `prompt-overlay`, `damage-overlay:rects:cells`, `cursor:pane:visible`, `overlay`) |

### Inspection

#### `snapshot`

Capture the current screen state of all panes. Snapshots are included in the
`PlaybookResult.snapshots` array and in interactive mode responses.

```
snapshot id=<string>
```

| Arg  | Type   | Required | Default | Description                                              |
| ---- | ------ | -------- | ------- | -------------------------------------------------------- |
| `id` | string | yes      | -       | Label for this snapshot (used to identify it in results) |

Each snapshot captures every pane's visible text, cursor position, focus state,
and index.

#### `screen`

Capture and return the current screen state. In batch mode, the step detail
contains JSON-serialized pane captures. In interactive mode, the response
`panes` field is populated.

```
screen
```

No arguments. Useful for LLM debugging -- inspect screen state without
asserting.

#### `status`

Query the current session status. Returns session ID, pane count, and focused
pane index in the step detail.

```
status
```

No arguments.

### Layout

#### `resize-viewport`

Change the terminal viewport dimensions.

```
resize-viewport cols=<u16> rows=<u16>
```

| Arg    | Type | Required | Default | Description      |
| ------ | ---- | -------- | ------- | ---------------- |
| `cols` | u16  | yes      | -       | New column count |
| `rows` | u16  | yes      | -       | New row count    |

### Services

#### `invoke-service`

Invoke a plugin service.

```
invoke-service capability=<cap> interface=<id> operation=<op> [kind=query|command] [payload=<json>]
```

| Arg          | Type   | Required | Default   | Description                    |
| ------------ | ------ | -------- | --------- | ------------------------------ |
| `capability` | string | yes      | -         | Plugin capability name         |
| `interface`  | string | yes      | -         | Service interface ID           |
| `operation`  | string | yes      | -         | Operation name                 |
| `kind`       | string | no       | `command` | `query`/`q` or `command`/`cmd` |
| `payload`    | string | no       | `""`      | JSON payload string            |

---

## Step Modifiers

### `!continue` — Continue on Error

Append `!continue` to any action line to prevent the playbook from stopping
if that step fails. The step is still recorded as `fail` in the results, and
`pass` will be `false`, but execution continues to the next step.

```
assert-screen contains='optional_check' !continue
assert-screen contains='required_check'
```

In TOML format, use `continue_on_error = true` on the step:

```toml
[[step]]
action = "assert-screen"
contains = "optional_check"
continue_on_error = true
```

This is useful for diagnostic playbooks that want to check multiple conditions
and report all failures, not just the first one.

## Variable Substitution

Playbook values support `${NAME}` variable references. Variables are resolved at
execution time, not parse time.

### Variable Sources

Variables are resolved in this order (first match wins):

1. **Runtime variables** -- dynamic values set during execution
2. **Static variables** -- defined via `@var` directives
3. **Environment variables** -- from the process environment
4. **Unresolved** -- if no match, `${NAME}` is left as-is (with a warning logged)

### Literal `${` Escaping

Use `$${...}` to produce a literal `${...}` without variable expansion:

```
send-keys keys='echo $${HOME}\r'   # sends literal ${HOME} to the terminal
```

The first `$` acts as an escape character. After resolution, `$${HOME}` becomes
the literal string `${HOME}`.

### Runtime Variables

| Variable          | Type           | Set by                                    | Description          |
| ----------------- | -------------- | ----------------------------------------- | -------------------- |
| `${SESSION_ID}`   | UUID string    | `new-session`                             | Current session UUID |
| `${SESSION_NAME}` | string         | `new-session`                             | Current session name |
| `${PANE_COUNT}`   | integer string | `new-session`, `split-pane`, `close-pane` | Number of panes      |
| `${FOCUSED_PANE}` | integer string | `new-session`, `focus-pane`               | Focused pane index   |

### Static Variables

Defined with `@var`:

```
@var BASE_DIR=/tmp/test
@var MARKER=test_marker_42

send-keys keys='cd ${BASE_DIR}\r'
wait-for pattern='${MARKER}'
```

Static variables take priority over environment variables with the same name.

---

## TOML Format

TOML playbooks use `[playbook]` for config and `[[step]]` for actions.

### `[playbook]` Section

| Field             | Type     | Default        | Description                         |
| ----------------- | -------- | -------------- | ----------------------------------- |
| `name`            | string   | none           | Playbook name                       |
| `description`     | string   | none           | Description                         |
| `viewport.cols`   | u16      | 80             | Viewport columns                    |
| `viewport.rows`   | u16      | 24             | Viewport rows                       |
| `shell`           | string   | system default | Shell binary                        |
| `timeout_ms`      | u64      | 30000          | Max execution time in ms            |
| `record`          | bool     | false          | Enable recording                    |
| `plugins.enable`  | string[] | []             | Plugin IDs to enable                |
| `plugins.disable` | string[] | []             | Plugin IDs to disable               |
| `vars`            | table    | {}             | Static variables (`NAME = "VALUE"`) |
| `env`             | table    | {}             | Environment variables               |
| `env_mode`        | string   | none           | `"inherit"` or `"clean"`            |
| `include`         | string[] | []             | Paths to include                    |

### `[[step]]` Entries

Each step requires an `action` field. Other fields are action-specific:

```toml
[[step]]
action = "new-session"
name = "my-session"

[[step]]
action = "send-keys"
keys = "echo hello\r"
pane = 1

[[step]]
action = "wait-for"
pattern = "hello"
timeout = 5000

[[step]]
action = "wait-for"
pattern = "flaky_output"
retry = 3

[[step]]
action = "assert-screen"
contains = "hello"

[[step]]
action = "assert-screen"
contains = "optional"
continue_on_error = true
```

### TOML Example

Equivalent to the DSL example in [Example 1](#example-1-basic-echo--assert):

```toml
[playbook]
name = "echo-test"
viewport = { cols = 80, rows = 24 }
shell = "sh"

[[step]]
action = "new-session"

[[step]]
action = "send-keys"
keys = "echo hello_world\r"

[[step]]
action = "wait-for"
pattern = "hello_world"

[[step]]
action = "assert-screen"
contains = "hello_world"
```

---

## Sandbox Environment

### How It Works

`bmux playbook run` (without `--target-server`) creates an ephemeral sandbox:

1. Creates a temp directory (`/tmp/bpb-<hex>`) with isolated config, runtime,
   data, and state subdirectories.
2. Writes a minimal `bmux.toml` config with shell and plugin overrides.
3. Spawns a `bmux server start` process pointing at the temp directories.
4. Waits for the server to accept connections (up to 15 seconds).
5. Executes all playbook steps against the sandbox.
6. Stops the server and cleans up the temp directory.

### Plugin Configuration

By default, generated sandbox configuration enables the playbook's typed-service
providers: sessions, contexts, clients, tabs, pane-runtime and workspaces.
Other bundled plugins, including presentation plugins, are disabled unless
enabled
explicitly. Use `@plugin` to add optional plugins or disable optional providers:

```
@plugin disable=bmux.tab_bar        # keep optional presentation disabled
@plugin enable=bmux.permissions     # add permissions to the typed-service baseline
```

Explicit disables are never overridden. Disabling a required typed-service
provider produces a descriptive configuration error before server startup.
An explicit `@sandbox-config` remains authoritative and is not rewritten to add
these providers; its service availability is the caller's responsibility.

---

## Assertions and Synchronization

### Best Practices for Deterministic Assertions

1. **Test bmux with programs whose output never changes.** The programs of
   [`start-program`](#programs-with-the-same-output-in-every-run) need no
   `wait-for`, and their screens can be checked exactly. The rest of this list
   is for shells and other real programs.

2. **Always use `wait-for` before `assert-screen`.** Output arrives
   asynchronously -- without a sync barrier, assertions may check stale screen
   content.

3. **Match on distinctive output, not prompts.** Shell prompts vary across
   machines and shells. Match on your command's output instead:

   ```
   send-keys keys='echo UNIQUE_MARKER_123\r'
   wait-for pattern='UNIQUE_MARKER_123'
   ```

4. **Use `\d+` for non-deterministic numbers.** PIDs, line counts, timestamps:

   ```
   wait-for pattern='process started, pid=\d+'
   ```

5. **Use `@env-mode clean` for maximum determinism.** This prevents the
   sandbox from inheriting unpredictable environment variables.

6. **Use `@shell sh` for portable playbooks.** `sh` behavior is more
   predictable across systems than bash/zsh.

7. **Prefer `contains` over `matches` when possible.** Substring matching is
   simpler and less fragile than regex.

---

## Programs with the Same Output in Every Run

A real program such as htop shows something else in every run, so a playbook can
only match parts of its screen, and still fails now and then. bmux brings
programs along whose screens a playbook can check to the last cell:

```
@viewport cols=80 rows=24
new-session
start-program name=processes data.count=0 data.process.7='ada 12.5 3.0 vim'
send-keys keys='M'
advance ms=1000
assert-screen contains='vim'
```

They need no other software on the machine. They run in a real pseudo terminal:
what they write goes through the pane runtime like any program's output, and
keys, pastes, mouse events, sizes and signals reach them the same way. Their
clock, random numbers and data come from the playbook and from nowhere else, so
the same playbook gives the same bytes in every run, on every system and however
busy the machine is.

**No `wait-for` and no `sleep` are needed.** A step that can reach a program
returns once the program has read everything it was sent, has reacted, and its
pane shows everything it wrote. `assert-screen` can follow at once.

They need a Unix host. On Windows `start-program` fails with a message: the
console there rewrites what a program writes and answers its queries itself, so
the bytes would not be the program's. `@driver attach-sim` has no terminal, so
it has no programs either.

### Starting a Program

#### `start-program`

```
start-program name=<program>|resource=<name> [split=vertical|horizontal] [pane=<u32>]
              [seed=<u64>] [clock=<time>] [time=manual|real] [data.<KEY>=<string>]...
```

| Arg          | Default               | Description                                                              |
| ------------ | --------------------- | ------------------------------------------------------------------------ |
| `name`       | -                     | A program from the list below                                            |
| `resource`   | -                     | A `@resource` that holds a [program of your own](#a-program-of-your-own) |
| `split`      | -                     | Open a new pane beside the target; without it the program replaces it    |
| `pane`       | focused pane          | The target pane                                                          |
| `seed`       | `0`                   | Start of the program's random numbers                                    |
| `clock`      | `2025-01-01T12:00:00` | The program's date and time at its start; it knows no time zone          |
| `time`       | `manual`              | `real` lets its clock run with the machine's                             |
| `data.<KEY>` | -                     | Values the program shows; C-style escapes, so `\n` is a line break       |

The program's pane has the focus afterwards. In TOML, data is a table:

```toml
[[step]]
action = "start-program"
name = "pager"
data = { text = "one\ntwo", name = "notes" }
```

| Program     | What it is                                               | Keys                                                             | Data                                                                                                                                 |
| ----------- | -------------------------------------------------------- | ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `processes` | Process viewer in the style of htop                      | arrows, `P` `M` `T` `N` sort, `/` filter, `F9` kill, `q`; mouse  | `count` of made-up processes (24), `process.PID`=`USER CPU% MEM% COMMAND`, `cores` (4), `cpu.N`, `memory` (MB), `interval` (1000 ms) |
| `pager`     | Pager as less                                            | arrows, space, `b`, `g`, `G`, `/` search, `n`, `q`; wheel        | `text`, or `lines` made-up ones (200); `name`                                                                                        |
| `editor`    | Full-screen editor with line numbers                     | typing, arrows, paste, `Ctrl-S`, `Ctrl-Q`; mouse                 | `text`, `file`                                                                                                                       |
| `prompt`    | Command line with editing and history on the main screen | as in a shell: `Ctrl-A` `E` `K` `U` `W` `L` `C` `D`, up and down | `prompt` (`"$ "`), `answer.LINE`: what the line LINE prints                                                                          |
| `log`       | Stream of log lines on the main screen                   | space pauses, `q`, `Ctrl-C`                                      | `interval` (100 ms), `count` after which it exits, `line` to write one now                                                           |
| `progress`  | Lines scrolling above a bar fixed to the last row        | `Ctrl-C`                                                         | `total` (100), `interval` (100 ms), `done` to jump to an item, `fail` to exit with 1 at an item                                      |
| `showcase`  | Colours, attributes, wide text, mouse and an image       | any key, paste or mouse event is shown; `q`                      | `image`: `kitty` (default), `sixel` or `none`                                                                                        |

`prompt` runs nothing: it knows `echo`, `lines N`, `date`, `clear`, `help`,
`exit CODE`, and the answers it is given.

### Driving a Program

Every step below takes `pane=<u32>`, the focused pane by default.

| Step                                  | What happens                                                                                                   |
| ------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `advance ms=<u64>`                    | This much of the program's time passes. Everything due by then happens, in order                               |
| `program-data data.<KEY>=<string>...` | Values change; an empty one takes a value away                                                                 |
| `program-signal signal=<name>`        | The process gets a signal: `HUP`, `INT`, `QUIT`, `KILL`, `USR1`, `USR2` or `TERM`                              |
| `program-slow ms=<u64> [bytes=<n>]`   | From now on output comes in pieces of about `bytes` (64), one every `ms` of the program's time; `ms=0` ends it |
| `program-crash`                       | The process dies of a memory fault and leaves its terminal as it was                                           |
| `program-exit [code=<n>]`             | The program gives the terminal back and exits                                                                  |
| `assert-program state=<state>`        | Fails unless the program is `running`, `exited [code=<n>]` or `killed [signal=<name>]`                         |

Time stands still unless `advance` moves it, so a slow program shows half a
screen for as long as the playbook likes:

```
start-program name=pager data.lines=50
program-slow ms=10 bytes=40
send-keys keys='G'
advance ms=20
snapshot id='half-drawn'
program-slow ms=0
```

Pieces end between characters and escape sequences, never inside one. A signal
ends a program unless it says otherwise, after it gave the terminal back; `KILL`
and a crash do not leave it that chance. The pane of a program that ended stays
with its last screen, and `start-program` can take its place again.

With `time=real` the program runs on its own, for playbooks that people watch or
that measure something. Its screen then depends on when it is looked at, and
`advance` is an error. `assert-program state=exited` or `killed` waits for such a
program to end, until the playbook's timeout.

Programs keep running while the playbook is in another session or tab, and time
stands still for them there. Steps reach only the panes of the tab it shows.
The same holds for panes that a zoomed pane hides: their programs go on once they
are shown again.

With `@driver real-attach`, `send-attach`, `paste-attach` and `terminal-event`
reach a program too, and those steps also wait for it.

### Checking a Screen Exactly

`assert-screen equals='...'` compares the whole text. To compare colours,
attributes, the cursor and the size too, keep the screen in a file:

```
@resource MENU=menu.toml
@resource MENU_SCREEN=menu.screen
new-session
start-program resource=MENU
assert-screen resource=MENU_SCREEN
```

```
size 30x5
cursor 1,2
screen alternate
|Menu
|> open
|  quit
style 0 0-3 bold
style 1 0-5 inverse
```

Rows and columns count from 0, as in `assert-cursor`. Rows start with `|`;
`style ROW FROM-TO` names every run of cells that does not look plain. Blank
rows at the end may be left out, and lines that start with `#` are comments. To
make such a file, start with an empty one: the step fails, and `actual` in the
JSON result is the file's content. Read it before you keep it. Images are not
part of it.

### A Program of Your Own

A TOML file describes a program as frames, what keys and signals do on each, and
what follows after a time:

```toml
start = "ask"              # the first frame in the file without it
alternate_screen = true    # false prints frame below frame on the main screen

[data]
user = "ada"               # start-program's data.user replaces it

[[frame]]
name = "ask"
text = """
{bold fg=yellow}Log in{/} as ${user}?
"""
cursor = [0, 14]           # row and column; hidden without it
[frame.keys]
y = "wait"                 # a frame,
q = "exit 3"               # or an exit code
[frame.signals]
USR1 = "wait"

[[frame]]
name = "wait"
text = "Please wait, it is ${clock}"
after = 1500               # after so many milliseconds
then = "done"

[[frame]]
name = "done"
text = "Welcome"
[frame.keys]
any = "ask"                # every key that is not listed
```

```
@resource LOGIN=login.toml
new-session
start-program resource=LOGIN data.user=grace
send-keys keys='y'
advance ms=1500
assert-screen equals='Welcome'
```

- `{bold}` starts a style and `{/}` ends it: `bold`, `dim`, `italic`,
  `underline`, `inverse`, `strike`, `fg=COLOUR` and `bg=COLOUR` with a name
  (`red`, `bright-red`), a number up to 255 or `#rrggbb`. Write `{{` for a brace.
- `${name}` is a value from the data, or `clock`, `date`, `elapsed` (in ms),
  `cols` or `rows`. Write `$$` for a dollar.
- Keys have the names `bmux drive press` knows: `q`, `enter`, `ctrl+c`, `f5`.
- A frame that names itself in `then` repeats, which makes a clock.

`bmux playbook validate` reads these files too and names what is wrong in them.
[Interactive mode](#interactive-mode-protocol) has no `@resource`, so it runs
only the programs that bmux brings along and compares no screen files.

---

## Interactive Mode Protocol

Interactive mode provides a socket-based REPL for LLM agents to control bmux
dynamically.

### Startup

```sh
bmux playbook interactive --viewport 80x24
```

On startup, bmux prints a JSON ready message to stdout:

```json
{
  "status": "ready",
  "socket": "/tmp/bpb-xxx/r/playbook.sock",
  "sandbox_root": "/tmp/bpb-xxx"
}
```

The LLM agent connects to the socket path and communicates via line-delimited
JSON.

### Wire Protocol

Interactive mode is JSON-op only in v2: one JSON object per line
(`\n`-delimited).

JSON op examples:

```json
{"op":"hello","protocol_version":1,"client":"llm-agent"}
{"op":"command","request_id":"r1","dsl":"new-session"}
{"op":"subscribe","event_types":["pane_output","cursor_delta","screen_delta"],"screen_delta_format":"line_ops"}
```

**Response:** one JSON object per `\n`.

### Response Schema

```json
{
  "type": "response" | "event" | "error",
  "seq": 1,
  "mono_ns": 1000000,
  "request_id": "optional-correlation-id",
  "status": "ok" | "fail" | "error",
  "action": "send-keys",
  "elapsed_ms": 12,
  "detail": "optional detail string",
  "error": "error message on failure",
  "snapshot": { "id": "...", "panes": [...] },
  "panes": [{ "index": 1, "focused": true, "screen_text": "...", "cursor_row": 0, "cursor_col": 5 }],
  "session_id": "uuid-string",
  "pane_count": 2,
  "focused_pane": 1
}
```

All fields except `status` are optional and omitted when not applicable.

| Field          | Present when                    | Type                                                  |
| -------------- | ------------------------------- | ----------------------------------------------------- |
| `status`       | always                          | `"ok"`, `"fail"`, or `"error"`                        |
| `action`       | action executed                 | string                                                |
| `elapsed_ms`   | action executed                 | u64                                                   |
| `detail`       | action has detail output        | string                                                |
| `error`        | status is `"fail"` or `"error"` | string                                                |
| `snapshot`     | `snapshot` action executed      | object                                                |
| `panes`        | `screen` command executed       | array of PaneCapture                                  |
| `session_id`   | `status` command executed       | UUID string                                           |
| `pane_count`   | `status` command executed       | u32                                                   |
| `focused_pane` | `status` command executed       | u32                                                   |
| `type`         | always                          | message class (`response`, `event`, `error`)          |
| `seq`          | always                          | monotonic message sequence number                     |
| `mono_ns`      | always                          | monotonic nanoseconds since interactive session start |
| `request_id`   | JSON `command`/op requests      | correlation id echoed in response                     |

### Special Commands

| Op                 | Description                                                                                            |
| ------------------ | ------------------------------------------------------------------------------------------------------ |
| `hello`            | Optional capability handshake.                                                                         |
| `command`          | Execute one DSL action line via `dsl` field (for example `new-session`, `send-keys`, `assert-screen`). |
| `status`           | Return session metadata (`session_id`, `pane_count`, `focused_pane`).                                  |
| `hydrate`          | Hydrate detailed data (`screen_full`, `event_window`, `incident`).                                     |
| `subscribe`        | Start live event streaming with filters and budgets.                                                   |
| `unsubscribe`      | Stop live event streaming.                                                                             |
| `set_watchpoint`   | Register anomaly watchpoint (`kind: "event_burst"`).                                                   |
| `clear_watchpoint` | Remove a watchpoint by id.                                                                             |
| `quit`             | End the interactive session.                                                                           |

### Push Output Events

After sending `subscribe`, the server pushes events as they arrive.

Pane output event:

```json
{
  "type": "event",
  "status": "ok",
  "event_type": "pane_output",
  "pane_index": 1,
  "output_data": "hello world\n"
}
```

Cursor delta event:

```json
{
  "type": "event",
  "status": "ok",
  "event_type": "cursor_delta",
  "cursor_delta": {
    "pane_index": 1,
    "from": { "row": 10, "col": 1 },
    "to": { "row": 10, "col": 12 },
    "distance": 11
  }
}
```

Screen delta event (LLM-friendly line ops):

```json
{
  "type": "event",
  "status": "ok",
  "event_type": "screen_delta",
  "screen_delta": {
    "pane_index": 1,
    "format": "line_ops",
    "base_hash": "9f1b2c3d4e5f6a70",
    "new_hash": "4f8e1d3ab2c04910",
    "ops": [
      { "op": "set_line", "row": 12, "text": "fn main() {" },
      { "op": "cursor", "row": 12, "col": 11 }
    ]
  }
}
```

Screen delta event (human-readable unified diff):

```json
{
  "type": "event",
  "status": "ok",
  "event_type": "screen_delta",
  "screen_delta": {
    "pane_index": 1,
    "format": "unified_diff",
    "base_hash": "9f1b2c3d4e5f6a70",
    "new_hash": "4f8e1d3ab2c04910",
    "diff": "@@ -13,1 +13,1 @@\n-fn mian() {\n+fn main() {\n"
  }
}
```

Push events have `event_type` set (e.g. `"output"`), which distinguishes them
from command responses. They may arrive between commands or interleaved with
command responses.

| Field         | Type   | Description                                                                                                                          |
| ------------- | ------ | ------------------------------------------------------------------------------------------------------------------------------------ |
| `event_type`  | string | Push event type (`pane_output`, `pane_input`, `cursor_delta`, `screen_delta`, `server_event`, `request_lifecycle`, `watchpoint_hit`) |
| `pane_index`  | u32    | The pane that produced the output                                                                                                    |
| `output_data` | string | The new output text (UTF-8, may contain escape sequences)                                                                            |

Watchpoint hit event:

```json
{
  "type": "event",
  "status": "ok",
  "event_type": "watchpoint_hit",
  "watchpoint_hit": {
    "id": "cursor-delta-burst-1",
    "kind": "event_burst",
    "watch_event_type": "cursor_delta",
    "pane_index": 1,
    "summary": "event burst detected: event_type=cursor_delta hits=3 min_hits=3 pane=1",
    "window_ms": 500,
    "min_hits": 3,
    "observed_hits": 3,
    "peak_distance": 12,
    "evidence_seq_start": 42,
    "evidence_seq_end": 42
  }
}
```

`subscribe` JSON options:

- `event_types`: array of event names (`pane_output`, `cursor_delta`, `screen_delta`, `watchpoint_hit`).
- `pane_indexes`: optional pane-index filter.
- `screen_delta_format`: `line_ops`, `unified_diff`, or `auto`.
  - `auto` resolves to `line_ops` for machine-readable clients (e.g. `client: "llm-agent"`) and `unified_diff` otherwise.
- `max_events_per_sec`: optional streaming event budget.
- `max_bytes_per_sec`: optional streaming byte budget.
- `coalesce_ms`: optional per-event-type coalescing interval.

`set_watchpoint` JSON options:

- `id`: required watchpoint id.
- `kind`: `event_burst`.
- `event_type`: required watched stream event (`pane_output`, `pane_input`, `cursor_delta`, `screen_delta`, `server_event`, `request_lifecycle`).
- `pane_index`: optional pane scope (defaults to any pane).
- `window_ms`: burst window in milliseconds (default `500`).
- `min_hits`: required hit count inside `window_ms` (default `3`).
- `contains_regex`: optional regex predicate (v1: supported for `event_type: "pane_output"` only).

Example (only trigger on pane output that matches):

```json
{"op":"set_watchpoint","id":"errors-only","kind":"event_burst","event_type":"pane_output","contains_regex":"(?i)error|panic","min_hits":1,"window_ms":1000}
```

`watchpoint_hit` cannot be watched in v1 (recursive watchpoint loops are
blocked).

`hydrate` JSON options:

- `kind: "screen_full"` for full pane snapshot.
- `kind: "event_window"` with `start_seq` and `end_seq`.
- `kind: "incident"` with `id` (watchpoint id) or `around_seq`, plus optional `window_radius`.

Use `unsubscribe` to stop receiving push events.

### Example Session

```
→ new-session
← {"status":"ok","action":"new-session","elapsed_ms":150,"detail":"session_id=a1b2c3..."}

→ send-keys keys='echo hello\r'
← {"status":"ok","action":"send-keys","elapsed_ms":5}

→ screen
← {"status":"ok","action":"screen","panes":[{"index":1,"focused":true,"screen_text":"$ echo hello\nhello\n$ ","cursor_row":2,"cursor_col":2}]}

→ assert-screen contains='hello'
← {"status":"ok","action":"assert-screen","elapsed_ms":10}

→ quit
← {"status":"ok","action":"quit"}
```

---

## Recording to Playbook Conversion

`bmux playbook from-recording` converts a recorded bmux session into a
runnable playbook. The recording can start at any time: it begins with the
panes, focus and size each session has at that moment, and the playbook makes
those first.

### What Gets Generated

A recording holds each pane's typed bytes (`pane-input-raw`) and output
(`pane-output-raw`), and each session's layout when it begins and whenever its
panes, focus or size change (`server-event`).

| Element           | Source                   | How                                                                                                                                                                                                                  |
| ----------------- | ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `new-session`     | A session's first layout | One for each session something happened in. Several sessions follow one another.                                                                                                                                     |
| `split-pane`      | Changes of layout        | With direction and ratio.                                                                                                                                                                                            |
| `focus-pane`      | Changes of focus         | With the index the pane has when the playbook runs.                                                                                                                                                                  |
| `close-pane`      | Changes of layout        | Only for panes that were closed, not for programs that ended.                                                                                                                                                        |
| `resize-viewport` | Changes of size          | The first size is the `@viewport`.                                                                                                                                                                                   |
| `send-keys`       | Typed bytes              | Text typed without a pause of a second, and the key that ends it, are one step. `pane=N` is added when the pane is not the focused one.                                                                              |
| `wait-for`        | Output                   | Before each next step, for each pane with new output: the shortest end of its screen that it did not show before. `timeout=` allows three times what the recording took since the pane was typed into, if above 5 s. |
| `assert-screen`   | Output                   | Up to 3 new lines above that end.                                                                                                                                                                                    |
| `sleep`           | Pauses without output    | Only when there is nothing to wait for: as long as the recording paused, 2 s at most.                                                                                                                                |
| `@timeout`        | All of these             | When the playbook may need more than the default.                                                                                                                                                                    |

### Pattern Robustness

Generated patterns are made robust to non-deterministic content:

- **Digit sequences** (`12345`) are replaced with `\d+`, also in `assert-screen`
- **Dates and random names** are left open: names of days and months, AM and PM,
  UUIDs, hashes, and words that mix letters and digits or capitals as chance does
  (`tmp.aB3xK9`). A line with one is not checked, and a `wait-for` that needs it
  waits for the command above it and the prompt below it. Some known names have
  such capitals too, such as `OpenSSL` and `PostgreSQL`; add a check of their lines
  by hand. Names that end in `Error` or `Exception` are checked, and what follows
  `tmp.` never is
- **Regex metacharacters** (`.`, `*`, `+`, `$`, etc.) are escaped
- **Structural text** (command names, paths, error messages) is preserved as
  literal matches

Other text that differs in each run is not recognised, such as random names of
plain words (`happy_newton`), one that looks like a word by chance (`build.xkqwzv`),
a time zone, or how many lines a command prints.
Edit such patterns by hand.

### Limitations

- The playbook starts new shells. Programs that ran before the recording began,
  their working directories and what they showed are not made again.
- The recording does not hold the shell or its environment. Where the prompt
  differs from the recorded one, edit the `wait-for` patterns, or set `@shell`
  and `@env`.
- Input that was not recorded cannot be typed. With `--no-capture-input` the
  playbook only checks output, and input typed into bmux's own private prompts
  is missing.
- Everything else that was typed is in the playbook, including a password typed
  where a program did not show it. A warning names the lines that type what no
  pane showed: each field of a form, text given up with Ctrl+C or Escape, and text
  of four characters or more that was never entered. It cannot tell a password that
  the output around it shows too. Read the playbook before you share it.
- Once a program ended, the playbook waits for the notice of that in its pane, and
  checks nothing more there: the program's last output may come before the notice
  or after it. A warning names the pane if it showed more than the notice and the
  `exit` that ended it.
- A pane that was restarted after its program ended is not restarted. The
  playbook warns of it.
- A recording that lacks a part, or ends in the middle of one, is converted as far
  as it goes, with a warning.
- On a busy machine a key's output can be recorded before the key. The playbook
  then waits for it too early; move that `wait-for` after the `send-keys`.
- Zoomed and floating panes, and panes moved or resized by hand, are not made
  again. The playbook warns of them.
- Recordings made before bmux recorded layouts become a playbook with a single
  80x24 pane, and a warning. Record again for a complete one.
- Some manual editing may be needed for complex workflows (e.g., interactive
  programs, timing-sensitive sequences).

---

## JSON Output Schema

When using `--json`, `bmux playbook run` outputs a `PlaybookResult`:

### `PlaybookResult`

```json
{
  "playbook_name": "my-test",
  "pass": true,
  "steps": [ ... ],
  "snapshots": [ ... ],
  "recording_id": "uuid-string",
  "recording_path": "/path/to/recording",
  "total_elapsed_ms": 1234,
  "error": "top-level error message"
}
```

| Field              | Type              | Always present | Description                       |
| ------------------ | ----------------- | -------------- | --------------------------------- |
| `playbook_name`    | string            | null           | yes                               |
| `pass`             | bool              | yes            | `true` if all steps passed        |
| `steps`            | StepResult[]      | yes            | Per-step results                  |
| `snapshots`        | SnapshotCapture[] | yes            | Captured snapshots (may be empty) |
| `recording_id`     | string            | null           | no                                |
| `recording_path`   | string            | null           | no                                |
| `total_elapsed_ms` | u64               | yes            | Wall-clock execution time         |
| `error`            | string            | null           | no                                |
| `sandbox_root`     | string            | null           | no                                |

### `StepResult`

```json
{
  "index": 0,
  "action": "send-keys",
  "status": "pass",
  "elapsed_ms": 5,
  "detail": "optional detail"
}
```

On failure, additional structured fields are included:

```json
{
  "index": 3,
  "action": "assert-screen",
  "status": "fail",
  "elapsed_ms": 12,
  "detail": "assert-screen: pane 1 does not contain 'expected_output'",
  "expected": "expected_output",
  "actual": "$ echo something_else\nsomething_else\n$ ",
  "failure_captures": [
    {
      "index": 1,
      "focused": true,
      "screen_text": "$ echo something_else\nsomething_else\n$ ",
      "cursor_row": 2,
      "cursor_col": 2
    }
  ]
}
```

| Field              | Type          | Description                     |
| ------------------ | ------------- | ------------------------------- |
| `index`            | u64           | Step index (0-based)            |
| `action`           | string        | Action name                     |
| `status`           | string        | `"pass"`, `"fail"`, or `"skip"` |
| `elapsed_ms`       | u64           | Step execution time             |
| `detail`           | string        | null                            |
| `expected`         | string        | null                            |
| `actual`           | string        | null                            |
| `failure_captures` | PaneCapture[] | null                            |

The `expected` and `actual` fields allow machine consumers (LLMs) to compare
expected vs actual values without parsing the `detail` string. The
`failure_captures` array provides the full screen state of every pane at the
moment of failure, regardless of which pane was being asserted on.

### `SnapshotCapture`

```json
{
  "id": "after_echo",
  "panes": [ ... ]
}
```

### `PaneCapture`

```json
{
  "index": 1,
  "focused": true,
  "screen_text": "$ echo hello\nhello\n$ ",
  "cursor_row": 2,
  "cursor_col": 2
}
```

| Field         | Type   | Description                                        |
| ------------- | ------ | -------------------------------------------------- |
| `index`       | u32    | Pane index (1-based)                               |
| `focused`     | bool   | Whether this pane has focus                        |
| `screen_text` | string | Visible text, trailing whitespace trimmed per line |
| `cursor_row`  | u16    | Cursor row (0-based)                               |
| `cursor_col`  | u16    | Cursor column (0-based)                            |

---

## Examples

### Example 1: Basic echo + assert

The simplest useful playbook: run a command, wait for output, verify it.

```
@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='echo hello_world\r'
wait-for pattern='hello_world'
assert-screen contains='hello_world'
```

### Example 2: Multi-pane workflow

Split the terminal, send different commands to each pane, verify both.

```
@viewport cols=120 rows=40
@shell sh
new-session
split-pane direction=vertical
send-keys keys='echo left_pane\r' pane=1
sleep ms=500
assert-screen contains='left_pane' pane=1
send-keys keys='echo right_pane\r' pane=2
sleep ms=500
assert-screen contains='right_pane' pane=2
```

### Example 3: Regex wait-for patterns

Use regex to match output with non-deterministic content.

```
@shell sh
new-session
send-keys keys='echo "pid=$$, count=42"\r'
wait-for pattern='pid=\d+, count=\d+'
```

### Example 4: Clean environment for determinism

Use `@env-mode clean` to ensure the sandbox has a predictable environment.

```
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
send-keys keys='echo $TERM\r'
wait-for pattern='xterm-256color'
assert-screen contains='xterm-256color'
```

### Example 5: Variables and environment overrides

Use `@var` for playbook-scoped constants and `@env` for process environment.

```
@shell sh
@var MARKER=unique_test_id_987
@env MY_APP_MODE=testing
new-session
send-keys keys='echo ${MARKER} $MY_APP_MODE\r'
wait-for pattern='${MARKER}'
assert-screen contains='unique_test_id_987 testing'
```

### Example 6: Snapshot inspection

Capture a named snapshot and inspect its content in the JSON output.

```
@shell sh
new-session
send-keys keys='ls /etc\r'
wait-for pattern='\$'
snapshot id=etc_listing
```

Run with `--json` and inspect `result.snapshots[0].panes[0].screen_text` to
see the directory listing.

### Example 7: Screen and status for debugging

Use `screen` and `status` to inspect state mid-playbook. Useful when developing
a playbook to understand what the terminal shows.

```
@shell sh
new-session
send-keys keys='echo step1\r'
sleep ms=300
screen
status
send-keys keys='echo step2\r'
sleep ms=300
screen
```

Each `screen` step's detail in the JSON output contains the full pane text at
that point in execution.

### Example 8: Expected failure testing

Verify that a specific error condition is detected.

```
@shell sh
new-session
send-keys keys='echo real_output\r'
wait-for pattern='real_output'
assert-screen contains='nonexistent_string'
```

This playbook is expected to fail. Run with `--json` and check
`result.pass == false` and the failing step's `detail` field for the actual
screen content.

### Example 9: Recording conversion workflow

1. Record a session (manual start/stop):

   ```sh
   bmux recording start --name startup-repro
   # ... do things in bmux ...
   bmux recording stop

   # inspect manual recording storage and defaults
   bmux recording path
   bmux recording status
   ```

   Or use a rolling capture cut without stopping the hidden rolling recorder:

   ```toml
   # ~/.config/bmux/config.toml
   [recording]
   enabled = true
   rolling_window_secs = 300

   # rolling capture categories (optional)
   rolling_capture_input = true
   rolling_capture_output = true
   rolling_capture_events = true
   rolling_capture_protocol_replies = false
   rolling_capture_images = false

   # or explicit allowlist (takes precedence over categories when non-empty)
   # rolling_event_kinds = ["pane_output_raw", "protocol_reply_raw", "pane_image"]
   ```

   ```sh
   # default cut window = full rolling window (300s in this example)
   bmux recording cut --name startup-snapshot
   # optional explicit window
   bmux recording cut --last-seconds 90
   ```

   You can override rolling behavior at server boot:

   ```sh
   # force on for this boot (and optionally override window)
   bmux server start --rolling-recording --rolling-window-secs 300

   # choose exact kinds for this boot
   bmux server start --rolling-window-secs 300 --rolling-event-kind-all
   bmux server start --rolling-window-secs 300 --rolling-event-kind pane-output-raw --rolling-event-kind protocol-reply-raw

   # category overrides for this boot
   bmux server start --rolling-capture-input --no-rolling-capture-events --rolling-capture-protocol-replies

   # force off for this boot
   bmux server start --no-rolling-recording

   # kill switch on a running server (and restart with runtime overrides)
   bmux server recording stop
   bmux server recording start --rolling-window-secs 120 --rolling-event-kind-all

   # inspect rolling storage path + status/usage
   bmux server recording path
   bmux server recording status

   # clear rolling data (default: restart if active)
   bmux server recording clear
   # clear and keep rolling stopped
   bmux server recording clear --no-restart
   ```

2. Convert to a playbook:

   ```sh
   bmux playbook from-recording <recording-id-or-name> --output repro.dsl
   ```

3. Review and edit the generated playbook. Read its `# warning:` comments
   first. The auto-generated `wait-for` patterns may need adjustment for your
   environment.

4. Run it:

   ```sh
   bmux playbook run repro.dsl --json
   ```

### Example 10: CLI variable overrides

Pass variables from the command line to override `@var` defaults:

```sh
# The playbook uses ${MARKER} which defaults to "test"
bmux playbook run test.dsl --var MARKER=production_check --json
```

### Example 11: Retry flaky operations

Use `retry=` on `wait-for` for operations that may not succeed immediately:

```
@shell sh
new-session
send-keys keys='./flaky_server.sh &\r'
wait-for pattern='server ready' timeout=3000 retry=3
```

### Example 12: Continue on error for diagnostics

Use `!continue` to check multiple conditions and report all failures:

```
@shell sh
new-session
send-keys keys='run_diagnostics\r'
wait-for pattern='\$'
assert-screen contains='check_1_ok' !continue
assert-screen contains='check_2_ok' !continue
assert-screen contains='check_3_ok' !continue
snapshot id=diagnostic_results
```

### Example 13: Literal variable references

Use `$${...}` to send literal `${...}` to the terminal:

```
@shell sh
new-session
send-keys keys='echo $${HOME}\r'
wait-for pattern='\$\{HOME\}'
```

### Example 14: LLM-generated playbook pattern

An LLM generating a playbook from a bug description should follow this pattern:

```
# 1. Set up a deterministic environment
@viewport cols=80 rows=24
@shell sh
@env-mode clean

# 2. Create a session
new-session

# 3. For each command:
#    a. send-keys with \r to execute
#    b. wait-for on distinctive output (not the prompt)
#    c. assert-screen to verify expected behavior

send-keys keys='mkdir -p /tmp/test_dir\r'
wait-for pattern='\$'
send-keys keys='ls /tmp/test_dir\r'
wait-for pattern='\$'

# 4. Assert the expected outcome
assert-screen not_contains='No such file'

# 5. Use snapshot for evidence capture
snapshot id=final_state
```

Key principles:

- Always use `@env-mode clean` and `@shell sh` for reproducibility.
- Always `wait-for` after `send-keys` before asserting.
- Match on command output, not shell prompts.
- Use `\d+` in patterns for numbers that may vary.
- Capture a snapshot at the end for debugging if the playbook fails.
