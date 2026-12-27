# Changing the configuration while bmux runs

bmux follows its configuration files. Save `bmux.toml`, or run `bmux config set KEY VALUE`, and
the server and every attached client use the new settings within about half a second. There is
nothing to reload by hand.

```sh
bmux config set behavior.mouse.enabled false
bmux config set 'plugins.settings."bmux.theme".theme' hacker
```

Put quotes around a part of a key that has dots in it, such as a plugin's id.

## What changes at once

- Key bindings, modes and their timeouts.
- The mouse, scrolling, clipboard and bell settings.
- The theme and the tab bar (`[plugins.settings."bmux.theme"]`,
  `[plugins.settings."bmux.tab_bar"]`), and any other plugin that says it takes its settings live.
- The active profile (`composition.active_profile`).

A theme named in the configuration replaces the one a client picked. Other changes of the theme's
settings keep what the client picked.

## What needs a restart

Some settings are read once, when something starts: the shell, compression or the ports of the web
presenter, for example. The configuration reference says of each setting "Changes apply live." or
"Changes need a restart." When one of the second kind changes, bmux goes on with the value it has,
and each attached client shows which setting waits. The settings that apply live and were saved
with it are used at once.

Settings of a client itself, such as `behavior.kitty_keyboard`, are read again when you detach and
attach. The others need the server to restart.

## Mistakes

A file that is not valid changes nothing. The attached clients show the file, line, key and what is
wrong, never the value, and bmux keeps the last good configuration until the file is right again:

```text
config not applied: bmux.toml:4:1: keybindings.global."alt+z": the value is not an action
```

A plugin can refuse its own settings, for example a theme that is not there. It keeps the ones it
has, and the clients show what the plugin says:

```text
bmux.theme keeps its previous settings: theme not found: hakcer, mode-aware
```

A plugin that gives no answer within 10 seconds does not run any more until bmux is restarted, and
the clients say so. What it was still busy with before does not count, unless that takes more than a
minute. Everything else goes on.

An unknown key and a key binding that cannot work are mistakes too. bmux starts in spite of these:
it leaves them out, or uses a default, and says which. Such a mistake is not in the way of other
changes. Once you correct it, bmux refuses it like any other when it comes back.

`bmux config set` checks the result in the same way and does not write a value that bmux would
refuse. It cannot know what a plugin will refuse.

The files looked at are those that were read, and the places where one was looked for: creating
`bmux.toml`, or deleting it, counts as a change too. A link that leads nowhere does not: it may be
between two versions of its target, so bmux keeps what it has and says so. In a slot these are the
slot's own file and the shared one under it.

A client whose configuration does not come
from these files keeps it, and its log says so. That is so for bterm windows, which have their own
[reload behavior](bterm-configuration.md#reload-behavior), and for programs that embed bmux with a
configuration of their own.

## For authors

- Plugins: declare `live-settings` in the BPDL component
  ([specification](bpdl-spec.md)) and take the settings in `Declarations::on_settings`
  ([author API](plugin-author-api.md)).
- Other programs: `bmux_config_composition` has the same mechanism for any configuration made of
  files. Its [README](../packages/config-composition/README.md) shows the pattern.
