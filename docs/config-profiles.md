# Config Profiles and Composition

BMUX supports full-config profile composition through the `[composition]` block.
Profiles can patch any config section (`general`, `behavior`, `keybindings`,
`plugins`, etc.), not just keymaps.

## Core Model

- `composition.active_profile`: selected profile id (optional).
- `composition.layer_order`: precedence order (optional).
- `composition.profiles.<id>.extends`: parent profiles (multiple supported).
- `composition.profiles.<id>.patch`: profile patch table (partial `BmuxConfig`).

Profile IDs are case-insensitive.

## Built-In Profiles

BMUX ships these profiles as normal profiles (not special-case code paths):

- `vim`
- `tmux_compat`
- `zellij_compat`

Built-in intent:

- `vim`: richer modal defaults (normal/insert/visual/command mode baseline)
- `tmux_compat`: tmux-like `ctrl+b` prefix flow and common pane/window keys
- `zellij_compat`: supported equivalents of canonical Zellij pane, tab, resize,
  scroll, and global `alt+...` bindings with passthrough input

Built-in patch content is sourced from regular TOML profile files in
`packages/config/profiles/` and merged through the same deep-merge logic as
user-defined profiles.

You can override or extend them the same way as user-defined profiles.

## Merge and Precedence Rules

- Deep merge is used for maps/tables.
- Scalars use last-writer-wins based on effective layer order.
- Arrays/lists use `replace` semantics.
- Multiple inheritance uses left-to-right parent application.
- When parents conflict, the **rightmost parent wins**.

Hard startup errors are raised for invalid composition input, including:

- unknown profiles
- unknown `layer_order` tokens
- inheritance cycles

## Layer Order Tokens

Supported `composition.layer_order` entries:

- `defaults`
- `config`
- `profile:active`
- `profile:<name>`

If `layer_order` is omitted:

- with `active_profile`: `defaults -> profile:active -> config`
- without `active_profile`: `defaults -> config`

## Example: Team Base + Personal Overlay

```toml
[composition]
active_profile = "dev_local"
layer_order = ["defaults", "profile:vim", "profile:team_base", "profile:active", "config"]

[composition.profiles.team_base]
extends = ["zellij_compat", "tmux_compat"]

[composition.profiles.team_base.patch.general]
server_timeout = 9000

[composition.profiles.team_base.patch.behavior]
pane_term = "xterm-256color"

[composition.profiles.team_base.patch.plugins]
enabled = ["bmux.tabs", "bmux.permissions"]

[composition.profiles.dev_local]
extends = ["team_base"]

[composition.profiles.dev_local.patch.keybindings]
initial_mode = "normal"

[composition.profiles.dev_local.patch.keybindings.modes.insert.bindings]
escape = "enter_mode normal"

[composition.profiles.dev_local.patch.keybindings.modes.normal.bindings]
i = "enter_mode insert"

# Local file section still applies according to layer_order.
[general]
scrollback_limit = 15000
```

## Quick Preset: tmux

```toml
[composition]
active_profile = "tmux_compat"
```

This enables the built-in tmux-style profile (including `ctrl+b` prefix and
common pane/window keys) as your active profile. As in tmux, the prefix and one
key run one command, then keys go to the pane again; `ctrl+b ctrl+b` sends one
`ctrl+b`. Your own keys belong in `[keybindings.runtime]`; those in
`[keybindings.modes.normal.bindings]` work after the prefix too, as long as no
key enters mode `normal`. `ctrl+b *` opens a
[floating pane](floating-panes.md), or hides and shows those of the tab, and
`ctrl+b @` floats or tiles the active pane. `ctrl+b [` enters scroll
mode, whose keys are tmux's `copy-mode-vi` ones (see [Scroll mode](#scroll-mode)).

## Quick Preset: zellij

```toml
[composition]
active_profile = "zellij_compat"
```

This enables supported equivalents of Zellij's canonical keybindings while
keeping terminal input in passthrough mode. Zellij's temporary pane, tab,
resize, and scroll modes are represented as sequential bmux chords such as
`ctrl+p h`, `ctrl+t n`, `ctrl+n +`, and `ctrl+s`. Direct global bindings such
as `alt+h` and `alt+n` remain global. `ctrl+p w` and `alt+f` open, hide and show
[floating panes](floating-panes.md); `ctrl+p e` floats or tiles the active pane.

The profile follows Zellij's upstream `zellij-utils/assets/config/default.kdl`
as its source of truth. Actions without a meaningful bmux equivalent are
omitted rather than mapped to unrelated behavior. These currently include
locked mode, pane/tab renaming, stacked panes, pane movement and
groups, synchronized tabs, scrollback editing, session-manager UI, and
writing a literal mode-prefix key. The profile turns the prefix off
(`prefix = ""`), so `ctrl+a` goes to the program in the pane. Personal prefix
schemes such as `ctrl+a` belong in user configuration, not this compatibility
profile.

## Scroll mode

Every profile here uses the default keys of scroll mode. They are vi's, and
`[keybindings.scroll]` replaces them.

| Keys                    | Actions                                                                      |
| ----------------------- | ---------------------------------------------------------------------------- |
| `h` `j` `k` `l`, arrows | `move_cursor_left`, `_down`, `_up`, `_right`                                 |
| `w` `b` `e`             | `move_cursor_next_word`, `move_cursor_previous_word`, `move_cursor_word_end` |
| `0` `$`                 | `move_cursor_line_start`, `move_cursor_line_end`                             |
| `ctrl+u` `ctrl+d`       | `scroll_up_half_page`, `scroll_down_half_page`                               |
| `ctrl+b` `ctrl+f`       | `scroll_up_page`, `scroll_down_page`                                         |
| `g` `shift+g`           | `scroll_top`, `scroll_bottom`                                                |
| `/` `?`                 | `search_forward`, `search_backward`                                          |
| `n` `shift+n`           | `search_next`, `search_previous`                                             |
| `v` `shift+v` `ctrl+v`  | `begin_selection`, `begin_line_selection`, `begin_block_selection`           |
| `y` `enter`             | `copy_scrollback`, `confirm_scrollback` (copies and leaves)                  |

A search goes through the whole history, also of a frozen view, and shows its
matches while the text is typed. The text is no pattern. Case matters once it has
an upper case letter. It is at most 256 bytes, and is edited as in other prompts:
`left`, `right`, `home`, `ctrl+a`, `ctrl+w`. `escape` gives up typing and goes
back; after that, it stops a search that is still going. A search that was
stopped, or that ended at 100,000 matches, does not go through output that comes
later.

## Compose tmux + zellij + local overrides

```toml
[composition]
active_profile = "my_combo"

[composition.profiles.my_combo]
extends = ["zellij_compat", "tmux_compat"]

[composition.profiles.my_combo.patch.general]
server_timeout = 9000
```

Because parent application is left-to-right, `tmux_compat` (rightmost here)
wins on conflicting settings. This order matters: `zellij_compat` turns the
prefix off, and `tmux_compat` sets it to `ctrl+b`. `bmux config profiles lint`
warns when a later profile turns off the prefix of an earlier one.

## Example: Rightmost Parent Wins

```toml
[composition]
active_profile = "child"

[composition.profiles.left.patch.general]
server_timeout = 100

[composition.profiles.right.patch.general]
server_timeout = 200

[composition.profiles.child]
extends = ["left", "right"]
```

Effective `general.server_timeout` is `200`.

## Keymap-Specific Notes

Modal keybindings are configured under `keybindings.modes`. Profile composition
can patch the whole keybinding block or only specific nested keys.

`keybindings.runtime` holds the keys after the prefix. They work in every
passthrough mode, and without the prefix in mode `normal`, together with the
keys that plugins propose. A mode's own bindings and `keybindings.global` win
over them; in mode `normal`, your runtime keys win over its default bindings.
Write the keys without the prefix (one written with it means the same).
Where your own keys in mode `normal` and in `keybindings.runtime` are the same,
or one starts with the other, those of the mode win, after the prefix too as
long as no key enters the mode; `bmux config profiles lint` names them.

`enter_mode <mode_id>` targets are validated at startup. Invalid targets fail
startup with a configuration error.

## CLI Helpers

Profile composition commands:

- `bmux config profiles list`
- `bmux config profiles show <profile-id>`
- `bmux config profiles resolve [profile-id]`
- `bmux config profiles explain [profile-id]`
- `bmux config profiles diff <from> <to>`
- `bmux config profiles lint`
- `bmux config profiles evaluate`
- `bmux config profiles switch <profile-id>`
- `bmux config profiles switch <profile-id> --dry-run`

`lint` exits with 1 and lists the problems (file, line and key) when a
configuration file has invalid settings or keys that bmux does not know.

## Setting Values and Repairing the File

`bmux config set KEY VALUE` takes a TOML value and changes only that key; comments
stay. It refuses a change that bmux would not accept, and then the file stays as it
was.

```sh
bmux config set behavior.mouse.enabled true
bmux config set plugins.disabled '["bmux.sidebar"]'
bmux config set plugins.settings.bmux.tab_bar.height 2
bmux config unset behavior.mouse.enabled
```

`bmux config unset KEY` removes a setting or a whole table from the file, so that its
default applies. This is also how to repair a setting that bmux no longer has, such as
`status_bar`.

The id of an installed plugin needs no quotes. Write any other part that has dots in
quotes: `'plugins.settings."my.plugin".key'`.

`bmux doctor`, `bmux config path`, `get`, `set`, `unset` and `profiles lint` also run when
bmux cannot start with the file, or with the plugins it selects. `doctor` names each wrong
setting with its line, and `config set` and `config unset` repair one setting at a time;
they list what else is still wrong. A file that is not TOML at all has to be corrected in an
editor.

All of these use the file of the active slot, if there is one. The file keeps its owner,
permissions and links. A read-only file, such as one that Nix manages, is not changed.

Keybinding explain command:

- `bmux keymap explain "ctrl+b %"`
- `bmux keymap explain "h" --mode normal`

Config file layering overrides:

- `BMUX_CONFIG=/path/extra.toml` adds an extra config layer on top of discovered config.
- `--config /path/extra.toml` adds another layer and takes precedence over `BMUX_CONFIG`.
- Relative paths in `BMUX_CONFIG` and `--config` resolve against the current working directory.
- Layers are merged deeply; arrays/lists are replaced by higher-precedence layers.
