# bmux_clipboard

BMUX's clipboard helpers use its own native backend: AppKit on macOS, Win32 on
Windows, and Wayland or X11 on supported Unix desktops.

## Text and images

- `copy_text` and `read_text` try the native backend first and retain platform command fallbacks for backend failures. `native_text::{read, write}` never starts a command; `read` distinguishes an absent text format from an empty string.
- `Clipboard::new()` selects a clipboard command for callers using the command-only handle.
- `copy_png_image` publishes an image; payload reads can return PNG bytes, including images recovered from a clipboard file reference.
- On Linux, command copying can recover a missing `WAYLAND_DISPLAY` when `XDG_RUNTIME_DIR` contains exactly one same-owner `wayland-<number>` socket. Recovery is local to the subprocess and does not follow symlinks or guess between desktops.
- X11 and Wayland ask a selection's owner for the text on every paste. An executable that calls `run_or_register_keeper` first thing in `main` (as `bmux` does) hands text copied with `copy_text` to a small process of its own, which ends when another program takes the clipboard. The text reaches it through a pipe, never through a file, an argument or the environment. There is no keeper inside an SSH session: a forwarded display ends with the connection, which would wait for it.
- Without a keeper (other executables, images, `native_text`), X11 persistence after normal writer exit depends on a clipboard manager. Handoff is bounded and is not guaranteed after abort or SIGKILL.

## Simulation

With the `simulator` feature every simulated machine has a clipboard of its own
(`src/simulator.rs`) in the place of the native backend. It is found through `DISPLAY`, as on
Linux: a machine without that has none. All else here, the choice of a backend and the
clipboard commands too, is what runs natively.

## Testing

For isolated desktops, `BMUX_CLIPBOARD_BACKEND=command` makes application-level
text copies use the platform clipboard command (`pbcopy` on macOS) without first
writing to the native clipboard. Command failure is reported; this selection
does not redirect reads, image writes, or direct native operations. The command is
tried without a display too, as it may be one of your own that reaches another machine.

`scripts/clipboard/linux/interop.py` checks both transports, and with `--bmux` that text copied in an attach outlives its detach, on a private Xvfb and a headless sway.

Never run clipboard interop tests against a personal clipboard. Use a disposable display for the ignored native roundtrip tests. The [macOS interop probe](../../scripts/clipboard/macos/README.md) uses a unique named pasteboard and does not exercise general-board permissions or GUI gestures. See the [Windows interop instructions](../../scripts/clipboard/windows/README.md) for that platform's isolation requirements.
