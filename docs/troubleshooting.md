# Troubleshooting

Use this flow when bmux behavior is unexpected.

## 1) Check Server and Session State

```bmux-cli
bmux server status --json
bmux list-sessions --json
bmux list-clients --json
```

## 2) Inspect Terminal Compatibility

```bmux-cli
bmux terminal doctor --json --trace --trace-limit 25
```

## 3) Validate a Repro Playbook

```bmux-playbook
new-session
send-keys keys='echo hello\r'
wait-for pattern='hello'
assert-screen contains='hello'
```

## 4) Capture Logs for Investigation

```bmux-cli
bmux logs tail --since 30m --lines 250 --no-follow
```

## 5) Plugin-Specific Triage

Plugin operator index:

- `docs/plugin-ops.md`

For plugin discovery/doctor/rebuild/run issues, use:

- `docs/plugin-triage-playbook.md`

For plugin performance gate failures and baseline comparisons, use:

- `docs/plugin-perf-troubleshooting.md`

## 6) Copied Text Does Not Arrive

Inside an SSH session, and on a machine without a clipboard, an attach copies through the terminal
it runs in (OSC 52). The status bar then says that the selection was sent to the terminal's
clipboard; whether the terminal took it, it never says:

- The terminal has to allow programs to set the clipboard (iTerm2 and others have a setting).
- tmux between bmux and the terminal needs `set-clipboard on`.
- Text over 74 KB is refused with a message.

`copy_to_terminal` in the `[clipboard]` section of the configuration turns this off (`"never"`) or
on for every copy (`"always"`).

If you have a clipboard command of your own that reaches the machine you sit at, name it `wl-copy`,
`xclip` or `xsel` (`pbcopy` on macOS), put it first on `PATH`, and set
`BMUX_CLIPBOARD_BACKEND=command` where you run `bmux attach`. It is then used first, also inside
SSH, and the terminal only when it fails.
