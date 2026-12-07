## `bmux`

Server-backed terminal multiplexer CLI

**Usage:** `bmux [OPTIONS]`

**Options:**

| Flag            | Description                                                   | Values                                    | Default |
| --------------- | ------------------------------------------------------------- | ----------------------------------------- | ------- |
| `--config`      | Merge an additional config file (highest precedence layer)    |                                           |         |
| `--target`      | Execute command against a configured target (local or remote) |                                           |         |
| `--runtime`     | Select named runtime instance (default: `default`)            |                                           |         |
| `-v, --verbose` | Enable verbose logging                                        | `true`, `false`                           |         |
| `--log-level`   | Set log level for file logging                                | `error`, `warn`, `info`, `debug`, `trace` |         |

**Subcommands:**

- `attach` — Attach to a session by name or UUID
- `server` — Server lifecycle and status tools
- `logs` — Logging diagnostics and utilities
- `config` — Configuration management and inspection
- `doctor` — Run system-wide health checks
- `keymap` — Keymap tools and diagnostics
- `terminal` — Terminal capability tools and diagnostics
- `sandbox` — Run bmux in an isolated ephemeral sandbox environment
- `slot` — Manage bmux slots (multi-version installs)
- `env` — Alias for `bmux slot ...` (same subcommand tree; useful alongside the standalone `bmux-env` binary for symmetry)
- `device-seal-broker` — Internal sshenv device-seal broker used by panes

### `bmux attach`

Attach to a session by name or UUID

**Usage:** `bmux attach [TARGET] [OPTIONS]`

**Arguments:**

| Name     | Description          | Required |
| -------- | -------------------- | -------- |
| `target` | Session name or UUID | no       |

**Options:**

| Flag                  | Description                                                                           | Values          | Default |
| --------------------- | ------------------------------------------------------------------------------------- | --------------- | ------- |
| `--web`               | Mirror this terminal view read-only in a browser (assets are prepared lazily)         | `true`, `false` |         |
| `--web-assets`        | Advanced asset-directory override; also enables browser mirroring                     |                 |         |
| `--web-host`          | Listener IP (default 127.0.0.1); authentication is opt-in                             |                 |         |
| `--web-public-host`   | Optional URL-display IP hint (not a request host restriction)                         |                 |         |
| `--web-allowed-hosts` | Restrict exact HTTP Host authorities, including ports (repeat or comma-separate)      | repeatable      |         |
| `--web-port`          | Browser port (default 8080); zero selects an ephemeral port                           |                 |         |
| `--web-auth`          | Browser access: none (default) or token (opt-in)                                      | `none`, `token` |         |
| `--web-only`          | Attach without terminal input/output; the first browser controls this view's viewport | `true`, `false` |         |
| `--follow`            | Follow target client UUID and attach to its selected session                          |                 |         |
| `--global`            | Keep following across target session switches (requires --follow)                     | `true`, `false` |         |

### `bmux server`

Server lifecycle and status tools

**Subcommands:**

- `start` — Start local bmux server
- `status` — Check server status
- `whoami-principal` — Show caller and server control principal identities
- `stop` — Request graceful server shutdown
- `autostart` — Manage native per-user server login autostart

#### `bmux server start`

Start local bmux server

**Usage:** `bmux server start [OPTIONS]`

**Options:**

| Flag                                    | Description                                                              | Values                                                                                                                                                          | Default |
| --------------------------------------- | ------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------- |
| `--daemon`                              | Run server in background daemon mode                                     | `true`, `false`                                                                                                                                                 |         |
| `--pane-shell-integration`              | Force-enable pane shell integration hooks for this server start          | `true`, `false`                                                                                                                                                 |         |
| `--no-pane-shell-integration`           | Disable pane shell integration hooks for this server start               | `true`, `false`                                                                                                                                                 |         |
| `--rolling-recording`                   | Enable hidden rolling recording on server boot for this run              | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-recording`                | Disable hidden rolling recording on server boot for this run             | `true`, `false`                                                                                                                                                 |         |
| `--rolling-window-secs`                 | Override rolling recording window in seconds for this run                |                                                                                                                                                                 |         |
| `--rolling-event-kind-all`              | Enable all supported rolling event kinds                                 | `true`, `false`                                                                                                                                                 |         |
| `--rolling-event-kind`                  | Explicit rolling event kind allowlist (repeatable)                       | `pane-input-raw`, `pane-output-raw`, `protocol-reply-raw`, `pane-image`, `server-event`, `request-start`, `request-done`, `request-error`, `custom`, repeatable |         |
| `--rolling-capture-input`               | Override rolling capture of pane input bytes for this run                | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-capture-input`            | Disable rolling capture of pane input bytes for this run                 | `true`, `false`                                                                                                                                                 |         |
| `--rolling-capture-output`              | Override rolling capture of pane output bytes for this run               | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-capture-output`           | Disable rolling capture of pane output bytes for this run                | `true`, `false`                                                                                                                                                 |         |
| `--rolling-capture-events`              | Override rolling capture of lifecycle/request/custom events for this run | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-capture-events`           | Disable rolling capture of lifecycle/request/custom events for this run  | `true`, `false`                                                                                                                                                 |         |
| `--rolling-capture-protocol-replies`    | Override rolling capture of protocol reply bytes for this run            | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-capture-protocol-replies` | Disable rolling capture of protocol reply bytes for this run             | `true`, `false`                                                                                                                                                 |         |
| `--rolling-capture-images`              | Override rolling capture of extracted pane images for this run           | `true`, `false`                                                                                                                                                 |         |
| `--no-rolling-capture-images`           | Disable rolling capture of extracted pane images for this run            | `true`, `false`                                                                                                                                                 |         |

#### `bmux server status`

Check server status

**Usage:** `bmux server status [OPTIONS]`

**Options:**

| Flag     | Description                 | Values          | Default |
| -------- | --------------------------- | --------------- | ------- |
| `--json` | Print server status as JSON | `true`, `false` |         |

#### `bmux server whoami-principal`

Show caller and server control principal identities

**Usage:** `bmux server whoami-principal [OPTIONS]`

**Options:**

| Flag     | Description                      | Values          | Default |
| -------- | -------------------------------- | --------------- | ------- |
| `--json` | Print principal identity as JSON | `true`, `false` |         |

#### `bmux server stop`

Request graceful server shutdown

#### `bmux server autostart`

Manage native per-user server login autostart

#### `bmux server autostart install`

Install or update native per-user login autostart

**Usage:** `bmux server autostart install [OPTIONS]`

**Options:**

| Flag           | Description                                                  | Values          | Default |
| -------------- | ------------------------------------------------------------ | --------------- | ------- |
| `--no-start`   | Enable autostart without starting the service immediately    | `true`, `false` |         |
| `--executable` | Executable path to persist in the native service declaration |                 |         |

#### `bmux server autostart uninstall`

Remove bmux-managed native per-user login autostart

#### `bmux server autostart status`

Show native autostart declaration, manager, and server status

**Usage:** `bmux server autostart status [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print status as JSON | `true`, `false` |         |

#### `bmux server autostart print`

Print the native service declaration without installing it

**Usage:** `bmux server autostart print [OPTIONS]`

**Options:**

| Flag           | Description                                                 | Values | Default |
| -------------- | ----------------------------------------------------------- | ------ | ------- |
| `--executable` | Executable path to render in the native service declaration |        |         |

### `bmux logs`

Logging diagnostics and utilities

**Subcommands:**

- `path` — Print effective log file path
- `level` — Print effective runtime log level

#### `bmux logs path`

Print effective log file path

**Usage:** `bmux logs path [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux logs level`

Print effective runtime log level

**Usage:** `bmux logs level [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

### `bmux config`

Configuration management and inspection

**Subcommands:**

- `path` — Print the config file path
- `show` — Print the effective configuration
- `get` — Get a configuration value by dotted key path
- `set` — Set a configuration value in the config file
- `profiles` — Manage composition profiles
- `scope` — Inspect scoped configuration resolution

#### `bmux config path`

Print the config file path

**Usage:** `bmux config path [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config show`

Print the effective configuration

**Usage:** `bmux config show [OPTIONS]`

**Options:**

| Flag     | Description                          | Values          | Default |
| -------- | ------------------------------------ | --------------- | ------- |
| `--json` | Print output as JSON instead of TOML | `true`, `false` |         |

#### `bmux config get`

Get a configuration value by dotted key path

**Usage:** `bmux config get <KEY> [OPTIONS]`

**Arguments:**

| Name  | Description                                                                         | Required |
| ----- | ----------------------------------------------------------------------------------- | -------- |
| `key` | Dotted key path (e.g. plugins.settings.bmux.tab_bar.height, behavior.mouse.enabled) | yes      |

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config set`

Set a configuration value in the config file

**Usage:** `bmux config set <KEY> <VALUE>`

**Arguments:**

| Name    | Description                                                                         | Required |
| ------- | ----------------------------------------------------------------------------------- | -------- |
| `key`   | Dotted key path (e.g. plugins.settings.bmux.tab_bar.height, behavior.mouse.enabled) | yes      |
| `value` | Value to set (booleans, integers, and strings are auto-detected)                    | yes      |

#### `bmux config profiles`

Manage composition profiles

#### `bmux config profiles list`

List known profile ids

**Usage:** `bmux config profiles list [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles show`

Show one profile patch and inheritance metadata

**Usage:** `bmux config profiles show <PROFILE> [OPTIONS]`

**Arguments:**

| Name      | Description | Required |
| --------- | ----------- | -------- |
| `profile` | Profile id  | yes      |

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles resolve`

Show resolved active profile and effective layers

**Usage:** `bmux config profiles resolve [PROFILE] [OPTIONS]`

**Arguments:**

| Name      | Description                | Required |
| --------- | -------------------------- | -------- |
| `profile` | Optional forced profile id | no       |

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles explain`

Explain layer-by-layer composition changes

**Usage:** `bmux config profiles explain [PROFILE] [OPTIONS]`

**Arguments:**

| Name      | Description                | Required |
| --------- | -------------------------- | -------- |
| `profile` | Optional forced profile id | no       |

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles switch`

Set active profile in config file

**Usage:** `bmux config profiles switch <PROFILE> [OPTIONS]`

**Arguments:**

| Name      | Description            | Required |
| --------- | ---------------------- | -------- |
| `profile` | Profile id to activate | yes      |

**Options:**

| Flag        | Description                            | Values          | Default |
| ----------- | -------------------------------------- | --------------- | ------- |
| `--dry-run` | Preview changes without writing config | `true`, `false` |         |
| `--json`    | Print output as JSON                   | `true`, `false` |         |

#### `bmux config profiles diff`

Diff two resolved profile configurations

**Usage:** `bmux config profiles diff <FROM> <TO> [OPTIONS]`

**Arguments:**

| Name   | Description     | Required |
| ------ | --------------- | -------- |
| `from` | From profile id | yes      |
| `to`   | To profile id   | yes      |

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles lint`

Validate profile graph and layer rules

**Usage:** `bmux config profiles lint [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config profiles evaluate`

Evaluate auto-select rules in current environment

**Usage:** `bmux config profiles evaluate [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

#### `bmux config scope`

Inspect scoped configuration resolution

#### `bmux config scope explain`

Explain scoped source discovery and effective config

**Usage:** `bmux config scope explain [OPTIONS]`

**Options:**

| Flag      | Description                                           | Values          | Default |
| --------- | ----------------------------------------------------- | --------------- | ------- |
| `--scope` | Scope name to resolve, e.g. pane, new-pane, or global |                 | `pane`  |
| `--cwd`   | Cwd used for discovering local bmux.toml overlays     |                 |         |
| `--json`  | Print output as JSON                                  | `true`, `false` |         |

### `bmux doctor`

Run system-wide health checks

**Usage:** `bmux doctor [OPTIONS]`

**Options:**

| Flag     | Description          | Values          | Default |
| -------- | -------------------- | --------------- | ------- |
| `--json` | Print output as JSON | `true`, `false` |         |

### `bmux keymap`

Keymap tools and diagnostics

**Subcommands:**

- `doctor` — Print compiled keymap and overlap diagnostics
- `explain` — Explain effective action for a key chord

#### `bmux keymap doctor`

Print compiled keymap and overlap diagnostics

**Usage:** `bmux keymap doctor [OPTIONS]`

**Options:**

| Flag     | Description               | Values          | Default |
| -------- | ------------------------- | --------------- | ------- |
| `--json` | Print diagnostics as JSON | `true`, `false` |         |

#### `bmux keymap explain`

Explain effective action for a key chord

**Usage:** `bmux keymap explain <KEY> [OPTIONS]`

**Arguments:**

| Name  | Description                                               | Required |
| ----- | --------------------------------------------------------- | -------- |
| `key` | Key chord to resolve (e.g. "ctrl+b n", "alt+h", "escape") | yes      |

**Options:**

| Flag     | Description                             | Values          | Default |
| -------- | --------------------------------------- | --------------- | ------- |
| `--mode` | Resolve inside a specific modal mode id |                 |         |
| `--json` | Print output as JSON                    | `true`, `false` |         |

### `bmux terminal`

Terminal capability tools and diagnostics

**Subcommands:**

- `doctor` — Show terminal capability profile used for panes
- `install-terminfo` — Install bmux-256color terminfo entry

#### `bmux terminal doctor`

Show terminal capability profile used for panes

**Usage:** `bmux terminal doctor [OPTIONS]`

**Options:**

| Flag             | Description                            | Values              | Default |
| ---------------- | -------------------------------------- | ------------------- | ------- |
| `--json`         | Print diagnostics as JSON              | `true`, `false`     |         |
| `--trace`        | Include recent protocol trace events   | `true`, `false`     |         |
| `--trace-limit`  | Limit number of trace events shown     |                     | `50`    |
| `--trace-family` | Filter trace events by protocol family | `csi`, `osc`, `dcs` |         |
| `--trace-pane`   | Filter trace events by pane id         |                     |         |

#### `bmux terminal install-terminfo`

Install bmux-256color terminfo entry

**Usage:** `bmux terminal install-terminfo [OPTIONS]`

**Options:**

| Flag      | Description                                    | Values          | Default |
| --------- | ---------------------------------------------- | --------------- | ------- |
| `--yes`   | Proceed without interactive confirmation       | `true`, `false` |         |
| `--check` | Check installability/status without installing | `true`, `false` |         |

### `bmux sandbox`

Run bmux in an isolated ephemeral sandbox environment

**Subcommands:**

- `dev` — Run bmux in a dev-friendly isolated sandbox using the invoked binary
- `attach` — Attach to a retained inherited-config sandbox
- `stop` — Stop only a retained inherited-config sandbox's server
- `run` — Run bmux in an isolated ephemeral environment
- `list` — List known sandbox directories and runtime status
- `status` — Show a summary of sandbox runtime and index health
- `inspect` — Inspect a sandbox by id or absolute path
- `tail` — Print sandbox log tail without full manifest output
- `open` — Open sandbox paths and repro context quickly
- `rerun` — Rerun command from an existing sandbox manifest
- `triage` — One-shot sandbox failure triage summary
- `doctor` — Diagnose sandbox readiness and health checks
- `bundle` — Bundle sandbox diagnostics and logs into a single directory
- `verify-bundle` — Verify a sandbox bundle against its recorded metadata
- `cleanup` — Clean up sandbox temp directories from sandbox runs
- `clean` — Opinionated cleanup defaults for day-to-day sandbox hygiene
- `rebuild-index` — Rebuild sandbox index from discovered sandbox manifests

#### `bmux sandbox dev`

Run bmux in a dev-friendly isolated sandbox using the invoked binary

**Usage:** `bmux sandbox dev [COMMAND] [OPTIONS]`

**Arguments:**

| Name      | Description                                              | Required |
| --------- | -------------------------------------------------------- | -------- |
| `command` | Optional bmux arguments; defaults to interactive startup | no       |

**Options:**

| Flag               | Description                                                      | Values                         | Default |
| ------------------ | ---------------------------------------------------------------- | ------------------------------ | ------- |
| `--inherit-config` | Snapshot normal settings while isolating all BMUX writable state | `true`, `false`                |         |
| `--bmux-bin`       | Path to bmux binary to execute (default: current executable)     |                                |         |
| `--env-mode`       | Sandbox environment mode                                         | `clean`, `inherit`, `hermetic` | `clean` |
| `--json`           | Output sandbox metadata as JSON                                  | `true`, `false`                |         |
| `--print-env`      | Print fully resolved environment map before executing command    | `true`, `false`                |         |
| `--timeout`        | Kill sandbox command if it exceeds this timeout in seconds       |                                |         |
| `--name`           | Optional human-friendly sandbox label                            |                                |         |

#### `bmux sandbox attach`

Attach to a retained inherited-config sandbox

**Usage:** `bmux sandbox attach <SANDBOX>`

**Arguments:**

| Name      | Description | Required |
| --------- | ----------- | -------- |
| `sandbox` |             | yes      |

#### `bmux sandbox stop`

Stop only a retained inherited-config sandbox's server

**Usage:** `bmux sandbox stop <SANDBOX>`

**Arguments:**

| Name      | Description | Required |
| --------- | ----------- | -------- |
| `sandbox` |             | yes      |

#### `bmux sandbox run`

Run bmux in an isolated ephemeral environment

**Usage:** `bmux sandbox run <COMMAND> [OPTIONS]`

**Arguments:**

| Name      | Description                                              | Required |
| --------- | -------------------------------------------------------- | -------- |
| `command` | bmux arguments to execute inside sandbox (pass after --) | yes      |

**Options:**

| Flag          | Description                                                   | Values                         | Default |
| ------------- | ------------------------------------------------------------- | ------------------------------ | ------- |
| `--bmux-bin`  | Path to bmux binary to execute (default: current executable)  |                                |         |
| `--env-mode`  | Sandbox environment mode                                      | `clean`, `inherit`, `hermetic` | `clean` |
| `--keep`      | Keep sandbox directory after command exits                    | `true`, `false`                |         |
| `--json`      | Output sandbox metadata as JSON                               | `true`, `false`                |         |
| `--print-env` | Print fully resolved environment map before executing command | `true`, `false`                |         |
| `--timeout`   | Kill sandbox command if it exceeds this timeout in seconds    |                                |         |
| `--name`      | Optional human-friendly sandbox label                         |                                |         |

#### `bmux sandbox list`

List known sandbox directories and runtime status

**Usage:** `bmux sandbox list [OPTIONS]`

**Options:**

| Flag       | Description                    | Values                                               | Default |
| ---------- | ------------------------------ | ---------------------------------------------------- | ------- |
| `--status` | Filter to matching status only | `running`, `stopped`, `failed`, `all`                | `all`   |
| `--source` | Filter to a sandbox source     | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--limit`  | Maximum entries to show        |                                                      | `20`    |
| `--json`   | Output as JSON                 | `true`, `false`                                      |         |

#### `bmux sandbox status`

Show a summary of sandbox runtime and index health

**Usage:** `bmux sandbox status [OPTIONS]`

**Options:**

| Flag     | Description    | Values          | Default |
| -------- | -------------- | --------------- | ------- |
| `--json` | Output as JSON | `true`, `false` |         |

#### `bmux sandbox inspect`

Inspect a sandbox by id or absolute path

**Usage:** `bmux sandbox inspect [SANDBOX] [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | no       |

**Options:**

| Flag              | Description                                              | Values                                               | Default |
| ----------------- | -------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--latest`        | Inspect the most recent sandbox                          | `true`, `false`                                      |         |
| `--latest-failed` | Inspect the most recent failed sandbox                   | `true`, `false`                                      |         |
| `--source`        | Filter source when resolving --latest or --latest-failed | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--tail`          | Number of log lines to tail from sandbox logs            |                                                      | `80`    |
| `--json`          | Output as JSON                                           | `true`, `false`                                      |         |

#### `bmux sandbox tail`

Print sandbox log tail without full manifest output

**Usage:** `bmux sandbox tail [SANDBOX] [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | no       |

**Options:**

| Flag              | Description                                              | Values                                               | Default |
| ----------------- | -------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--latest`        | Tail the most recent sandbox                             | `true`, `false`                                      |         |
| `--latest-failed` | Tail the most recent failed sandbox                      | `true`, `false`                                      |         |
| `--source`        | Filter source when resolving --latest or --latest-failed | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--tail`          | Number of log lines to tail from sandbox logs            |                                                      | `80`    |
| `--json`          | Output as JSON                                           | `true`, `false`                                      |         |

#### `bmux sandbox open`

Open sandbox paths and repro context quickly

**Usage:** `bmux sandbox open [SANDBOX] [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | no       |

**Options:**

| Flag              | Description                                              | Values                                               | Default |
| ----------------- | -------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--latest`        | Open the most recent sandbox                             | `true`, `false`                                      |         |
| `--latest-failed` | Open the most recent failed sandbox                      | `true`, `false`                                      |         |
| `--source`        | Filter source when resolving --latest or --latest-failed | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--json`          | Output as JSON                                           | `true`, `false`                                      |         |

#### `bmux sandbox rerun`

Rerun command from an existing sandbox manifest

**Usage:** `bmux sandbox rerun [SANDBOX] [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | no       |

**Options:**

| Flag              | Description                                                   | Values                                               | Default |
| ----------------- | ------------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--latest`        | Rerun the most recent sandbox                                 | `true`, `false`                                      |         |
| `--latest-failed` | Rerun the most recent failed sandbox                          | `true`, `false`                                      |         |
| `--source`        | Filter source when resolving --latest or --latest-failed      | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--bmux-bin`      | Override bmux binary path from manifest                       |                                                      |         |
| `--env-mode`      | Override sandbox environment mode from manifest               | `clean`, `inherit`, `hermetic`                       |         |
| `--keep`          | Keep rerun sandbox directory after command exits              | `true`, `false`                                      |         |
| `--json`          | Output sandbox metadata as JSON                               | `true`, `false`                                      |         |
| `--print-env`     | Print fully resolved environment map before executing command | `true`, `false`                                      |         |
| `--timeout`       | Kill rerun command if it exceeds this timeout in seconds      |                                                      |         |
| `--name`          | Optional human-friendly sandbox label                         |                                                      |         |

#### `bmux sandbox triage`

One-shot sandbox failure triage summary

**Usage:** `bmux sandbox triage [SANDBOX] [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | no       |

**Options:**

| Flag                     | Description                                                              | Values                                               | Default |
| ------------------------ | ------------------------------------------------------------------------ | ---------------------------------------------------- | ------- |
| `--latest`               | Triage the most recent sandbox                                           | `true`, `false`                                      |         |
| `--latest-failed`        | Triage the most recent failed sandbox                                    | `true`, `false`                                      |         |
| `--source`               | Filter source when resolving --latest or --latest-failed                 | `sandbox-cli`, `playbook`, `recording-verify`, `all` | `all`   |
| `--tail`                 | Number of log lines to tail from sandbox logs                            |                                                      | `80`    |
| `--rerun`                | Rerun command from selected sandbox manifest                             | `true`, `false`                                      |         |
| `--bmux-bin`             | Override bmux binary path from manifest for rerun                        |                                                      |         |
| `--env-mode`             | Override sandbox environment mode from manifest for rerun                | `clean`, `inherit`, `hermetic`                       |         |
| `--keep`                 | Keep rerun sandbox directory after command exits                         | `true`, `false`                                      |         |
| `--print-env`            | Print fully resolved environment map before rerun command                | `true`, `false`                                      |         |
| `--timeout`              | Kill rerun command if it exceeds this timeout in seconds                 |                                                      |         |
| `--name`                 | Optional human-friendly sandbox label for rerun                          |                                                      |         |
| `--bundle`               | Bundle selected sandbox diagnostics after triage                         | `true`, `false`                                      |         |
| `--bundle-output`        | Optional output directory for triage bundle (default: ./sandbox-bundles) |                                                      |         |
| `--bundle-strict-verify` | Fail triage when bundle verification reports unexpected extra artifacts  | `true`, `false`                                      |         |
| `--json`                 | Output as JSON                                                           | `true`, `false`                                      |         |

#### `bmux sandbox doctor`

Diagnose sandbox readiness and health checks

**Usage:** `bmux sandbox doctor [OPTIONS]`

**Options:**

| Flag        | Description                                                    | Values          | Default |
| ----------- | -------------------------------------------------------------- | --------------- | ------- |
| `--id`      | Optional sandbox id/path for targeted checks                   |                 |         |
| `--fix`     | Apply automatic sandbox repair actions                         | `true`, `false` |         |
| `--dry-run` | Preview repair actions without mutating state (requires --fix) | `true`, `false` |         |
| `--json`    | Output as JSON                                                 | `true`, `false` |         |

#### `bmux sandbox bundle`

Bundle sandbox diagnostics and logs into a single directory

**Usage:** `bmux sandbox bundle <SANDBOX> [OPTIONS]`

**Arguments:**

| Name      | Description                            | Required |
| --------- | -------------------------------------- | -------- |
| `sandbox` | Sandbox id (bmux-sbx-...) or full path | yes      |

**Options:**

| Flag                    | Description                                                 | Values          | Default |
| ----------------------- | ----------------------------------------------------------- | --------------- | ------- |
| `--output`              | Optional output directory path (default: ./sandbox-bundles) |                 |         |
| `--include-env`         | Include environment/context snapshot in bundle              | `true`, `false` |         |
| `--include-index-state` | Include current sandbox index state in bundle               | `true`, `false` |         |
| `--include-doctor`      | Include doctor checks snapshot in bundle                    | `true`, `false` |         |
| `--verify`              | Verify generated bundle against recorded metadata           | `true`, `false` |         |
| `--json`                | Output as JSON                                              | `true`, `false` |         |

#### `bmux sandbox verify-bundle`

Verify a sandbox bundle against its recorded metadata

**Usage:** `bmux sandbox verify-bundle <BUNDLE_DIR> [OPTIONS]`

**Arguments:**

| Name         | Description           | Required |
| ------------ | --------------------- | -------- |
| `bundle_dir` | Bundle directory path | yes      |

**Options:**

| Flag       | Description                                          | Values          | Default |
| ---------- | ---------------------------------------------------- | --------------- | ------- |
| `--strict` | Fail when bundle contains unexpected extra artifacts | `true`, `false` |         |
| `--json`   | Output as JSON                                       | `true`, `false` |         |

#### `bmux sandbox cleanup`

Clean up sandbox temp directories from sandbox runs

**Usage:** `bmux sandbox cleanup [OPTIONS]`

**Options:**

| Flag            | Description                                                   | Values                                               | Default |
| --------------- | ------------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--dry-run`     | Only list orphaned dirs without deleting                      | `true`, `false`                                      |         |
| `--failed-only` | Remove only failed/aborted sandboxes                          | `true`, `false`                                      |         |
| `--all-status`  | Include both failed and non-failed sandboxes                  | `true`, `false`                                      |         |
| `--older-than`  | Minimum age in seconds before sandbox is eligible for cleanup |                                                      |         |
| `--source`      | Filter to a sandbox source                                    | `sandbox-cli`, `playbook`, `recording-verify`, `all` |         |
| `--json`        | Output as JSON                                                | `true`, `false`                                      |         |

#### `bmux sandbox clean`

Opinionated cleanup defaults for day-to-day sandbox hygiene

**Usage:** `bmux sandbox clean [OPTIONS]`

**Options:**

| Flag           | Description                                                   | Values                                               | Default |
| -------------- | ------------------------------------------------------------- | ---------------------------------------------------- | ------- |
| `--dry-run`    | Only list orphaned dirs without deleting                      | `true`, `false`                                      |         |
| `--all-status` | Include both failed and non-failed sandboxes                  | `true`, `false`                                      |         |
| `--older-than` | Minimum age in seconds before sandbox is eligible for cleanup |                                                      |         |
| `--source`     | Filter to a sandbox source                                    | `sandbox-cli`, `playbook`, `recording-verify`, `all` |         |
| `--json`       | Output as JSON                                                | `true`, `false`                                      |         |

#### `bmux sandbox rebuild-index`

Rebuild sandbox index from discovered sandbox manifests

**Usage:** `bmux sandbox rebuild-index [OPTIONS]`

**Options:**

| Flag     | Description    | Values          | Default |
| -------- | -------------- | --------------- | ------- |
| `--json` | Output as JSON | `true`, `false` |         |

### `bmux slot`

Manage bmux slots (multi-version installs)

**Subcommands:**

- `list` — List all declared slots and the presentational default
- `show` — Show one slot's full resolved detail
- `paths` — Print this slot's resolved paths (config/runtime/data/state/log)
- `doctor` — Validate the slot manifest: names, duplicate runtime dirs, binaries, per-slot configs
- `install` — Register a new slot
- `uninstall` — Remove a slot from the manifest and delete its `bmux-<name>` binary
- `shell` — Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`
- `exec` — Run a command with a slot's env applied (re-execs via execvp)
- `print` — Print the resolved env-var set as structured data

#### `bmux slot list`

List all declared slots and the presentational default

**Usage:** `bmux slot list [OPTIONS]`

**Options:**

| Flag       | Description   | Values                | Default |
| ---------- | ------------- | --------------------- | ------- |
| `--format` | Output format | `toml`, `json`, `nix` | `toml`  |

#### `bmux slot show`

Show one slot's full resolved detail

**Usage:** `bmux slot show [NAME] [OPTIONS]`

**Arguments:**

| Name   | Description                            | Required |
| ------ | -------------------------------------- | -------- |
| `name` | Slot name. Defaults to the active slot | no       |

**Options:**

| Flag       | Description   | Values                | Default |
| ---------- | ------------- | --------------------- | ------- |
| `--format` | Output format | `toml`, `json`, `nix` | `toml`  |

#### `bmux slot paths`

Print this slot's resolved paths (config/runtime/data/state/log)

**Usage:** `bmux slot paths [NAME]`

**Arguments:**

| Name   | Description                            | Required |
| ------ | -------------------------------------- | -------- |
| `name` | Slot name. Defaults to the active slot | no       |

#### `bmux slot doctor`

Validate the slot manifest: names, duplicate runtime dirs, binaries, per-slot
configs

#### `bmux slot install`

Register a new slot

**Usage:** `bmux slot install <NAME> <BINARY> [OPTIONS]`

**Arguments:**

| Name     | Description                                              | Required |
| -------- | -------------------------------------------------------- | -------- |
| `name`   | Slot name (validates as `[A-Za-z0-9._-]+`, not reserved) | yes      |
| `binary` | Path to the source `bmux` binary                         | yes      |

**Options:**

| Flag                | Description                                                                                                                               | Values                | Default   |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | --------------------- | --------- |
| `--no-inherit-base` | Disable base-config inheritance for this slot                                                                                             | `true`, `false`       |           |
| `--mode`            | Symlink (default) or copy the binary into bin_dir                                                                                         | `symlink`, `copy`     | `symlink` |
| `--bin-dir`         | Destination bin dir for `bmux-<name>`. Defaults to ~/.local/bin (or `$BMUX_SLOTS_BIN_DIR`)                                                |                       |           |
| `--format`          | Output format for the printed block                                                                                                       | `toml`, `json`, `nix` | `toml`    |
| `--dry-run`         | Do not modify disk; only print what would happen                                                                                          | `true`, `false`       |           |
| `--overwrite`       | Replace an existing slot with the same name. Without this flag duplicates are refused (after an interactive prompt, if a TTY is attached) | `true`, `false`       |           |
| `-y, --yes`         | Skip interactive confirmation prompts. When replacing an existing slot, `--overwrite` is still required                                   | `true`, `false`       |           |

#### `bmux slot uninstall`

Remove a slot from the manifest and delete its `bmux-<name>` binary

**Usage:** `bmux slot uninstall <NAME> [OPTIONS]`

**Arguments:**

| Name   | Description | Required |
| ------ | ----------- | -------- |
| `name` | Slot name   | yes      |

**Options:**

| Flag        | Description                                       | Values          | Default |
| ----------- | ------------------------------------------------- | --------------- | ------- |
| `--purge`   | Also remove the slot's config/data/state/log dirs | `true`, `false` |         |
| `--bin-dir` | Destination bin dir the slot binary lives in      |                 |         |

#### `bmux slot shell`

Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`

**Usage:** `bmux slot shell [OPTIONS]`

**Options:**

| Flag      | Description | Values                                                          | Default |
| --------- | ----------- | --------------------------------------------------------------- | ------- |
| `--shell` |             | `auto`, `bash`, `zsh`, `fish`, `nushell`, `powershell`, `posix` | `auto`  |

#### `bmux slot exec`

Run a command with a slot's env applied (re-execs via execvp)

**Usage:** `bmux slot exec <SLOT> <ARGV>`

**Arguments:**

| Name   | Description           | Required |
| ------ | --------------------- | -------- |
| `slot` | Slot name to activate | yes      |
| `argv` | Command and arguments | yes      |

#### `bmux slot print`

Print the resolved env-var set as structured data

**Usage:** `bmux slot print [OPTIONS]`

**Options:**

| Flag       | Description | Values                         | Default |
| ---------- | ----------- | ------------------------------ | ------- |
| `--format` |             | `shell`, `json`, `nix`, `fish` | `shell` |

### `bmux env`

Alias for `bmux slot ...` (same subcommand tree; useful alongside the standalone
`bmux-env` binary for symmetry)

**Subcommands:**

- `list` — List all declared slots and the presentational default
- `show` — Show one slot's full resolved detail
- `paths` — Print this slot's resolved paths (config/runtime/data/state/log)
- `doctor` — Validate the slot manifest: names, duplicate runtime dirs, binaries, per-slot configs
- `install` — Register a new slot
- `uninstall` — Remove a slot from the manifest and delete its `bmux-<name>` binary
- `shell` — Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`
- `exec` — Run a command with a slot's env applied (re-execs via execvp)
- `print` — Print the resolved env-var set as structured data

#### `bmux env list`

List all declared slots and the presentational default

**Usage:** `bmux env list [OPTIONS]`

**Options:**

| Flag       | Description   | Values                | Default |
| ---------- | ------------- | --------------------- | ------- |
| `--format` | Output format | `toml`, `json`, `nix` | `toml`  |

#### `bmux env show`

Show one slot's full resolved detail

**Usage:** `bmux env show [NAME] [OPTIONS]`

**Arguments:**

| Name   | Description                            | Required |
| ------ | -------------------------------------- | -------- |
| `name` | Slot name. Defaults to the active slot | no       |

**Options:**

| Flag       | Description   | Values                | Default |
| ---------- | ------------- | --------------------- | ------- |
| `--format` | Output format | `toml`, `json`, `nix` | `toml`  |

#### `bmux env paths`

Print this slot's resolved paths (config/runtime/data/state/log)

**Usage:** `bmux env paths [NAME]`

**Arguments:**

| Name   | Description                            | Required |
| ------ | -------------------------------------- | -------- |
| `name` | Slot name. Defaults to the active slot | no       |

#### `bmux env doctor`

Validate the slot manifest: names, duplicate runtime dirs, binaries, per-slot
configs

#### `bmux env install`

Register a new slot

**Usage:** `bmux env install <NAME> <BINARY> [OPTIONS]`

**Arguments:**

| Name     | Description                                              | Required |
| -------- | -------------------------------------------------------- | -------- |
| `name`   | Slot name (validates as `[A-Za-z0-9._-]+`, not reserved) | yes      |
| `binary` | Path to the source `bmux` binary                         | yes      |

**Options:**

| Flag                | Description                                                                                                                               | Values                | Default   |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | --------------------- | --------- |
| `--no-inherit-base` | Disable base-config inheritance for this slot                                                                                             | `true`, `false`       |           |
| `--mode`            | Symlink (default) or copy the binary into bin_dir                                                                                         | `symlink`, `copy`     | `symlink` |
| `--bin-dir`         | Destination bin dir for `bmux-<name>`. Defaults to ~/.local/bin (or `$BMUX_SLOTS_BIN_DIR`)                                                |                       |           |
| `--format`          | Output format for the printed block                                                                                                       | `toml`, `json`, `nix` | `toml`    |
| `--dry-run`         | Do not modify disk; only print what would happen                                                                                          | `true`, `false`       |           |
| `--overwrite`       | Replace an existing slot with the same name. Without this flag duplicates are refused (after an interactive prompt, if a TTY is attached) | `true`, `false`       |           |
| `-y, --yes`         | Skip interactive confirmation prompts. When replacing an existing slot, `--overwrite` is still required                                   | `true`, `false`       |           |

#### `bmux env uninstall`

Remove a slot from the manifest and delete its `bmux-<name>` binary

**Usage:** `bmux env uninstall <NAME> [OPTIONS]`

**Arguments:**

| Name   | Description | Required |
| ------ | ----------- | -------- |
| `name` | Slot name   | yes      |

**Options:**

| Flag        | Description                                       | Values          | Default |
| ----------- | ------------------------------------------------- | --------------- | ------- |
| `--purge`   | Also remove the slot's config/data/state/log dirs | `true`, `false` |         |
| `--bin-dir` | Destination bin dir the slot binary lives in      |                 |         |

#### `bmux env shell`

Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`

**Usage:** `bmux env shell [OPTIONS]`

**Options:**

| Flag      | Description | Values                                                          | Default |
| --------- | ----------- | --------------------------------------------------------------- | ------- |
| `--shell` |             | `auto`, `bash`, `zsh`, `fish`, `nushell`, `powershell`, `posix` | `auto`  |

#### `bmux env exec`

Run a command with a slot's env applied (re-execs via execvp)

**Usage:** `bmux env exec <SLOT> <ARGV>`

**Arguments:**

| Name   | Description           | Required |
| ------ | --------------------- | -------- |
| `slot` | Slot name to activate | yes      |
| `argv` | Command and arguments | yes      |

#### `bmux env print`

Print the resolved env-var set as structured data

**Usage:** `bmux env print [OPTIONS]`

**Options:**

| Flag       | Description | Values                         | Default |
| ---------- | ----------- | ------------------------------ | ------- |
| `--format` |             | `shell`, `json`, `nix`, `fish` | `shell` |

### `bmux device-seal-broker`

Internal sshenv device-seal broker used by panes
