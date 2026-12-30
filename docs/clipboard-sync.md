# Clipboard sync

Programs in panes run where the server runs, and paste from the clipboard there. When that is not
the clipboard you copy to, bmux hands yours over: text and images.

## When it applies

Only a server on the same computer is given your clipboard, never one on another, however you are
connected to it. And only when it uses another clipboard than your terminal does, for example:

- the server was started in another login, or on another display;
- on macOS, where bmux cannot tell which desktop the server uses: it compares what both
  clipboards hold, and hands over what differs.

bmux asks the server which computer it is on, as a local connection can be forwarded to another
one, for example by `ssh -L`. A server that does not answer that, as older ones do not, is given
nothing.

**On Windows nothing is handed over.** bmux cannot tell there which computer a server is on.

On an ordinary Linux desktop the server and your terminal share one clipboard, and nothing is
handed over.

This applies to `bmux attach` and to bterm alike. bmux looks at the clipboard when you attach, when
the terminal gets the focus, and at the first input after a pause of two seconds. An attach that
may only watch hands over nothing.

## What is never handed over

- What a program marked as secret, as password managers do: the format
  `x-kde-passwordManagerHint` on Linux, and `org.nspasteboard.ConcealedType` and `TransientType`
  on macOS. When bmux cannot find out whether the contents are marked, it hands over nothing. A
  password copied by a program that does not mark it looks like any other text.
- Text over 1 MiB and images over 10 MiB (`max_text_bytes`, `max_image_bytes`,
  `max_total_bytes`).

The contents are not written to bmux's logs. An image is also stored as a file in the server's
state directory, under `clipboard`.

## Turning it off

```toml
[clipboard.remote_sync]
enabled = false
```

or only one kind, with `text = false` or `images = false`. The change applies to attached terminals
at once.

This does not affect copying from a pane to your clipboard, which `clipboard.osc52` and
`clipboard.copy_to_terminal` control.
