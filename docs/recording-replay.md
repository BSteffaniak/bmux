# Replay, compare and export recordings

Find a recording with `bmux recording list`. The commands below take its id, the
beginning of the id, or its name; exports other than asciicast take the id only.

## Replay

```sh
bmux recording replay demo
bmux recording replay demo --mode interactive --speed 2
```

The replay draws the recorded screens on your terminal's alternate screen.
Recorded output never reaches your terminal as it is, so the modes and queries in
it have no effect there. Your terminal is restored when the replay ends, also
after Ctrl+C, a signal or an error. `watch`, the default mode, leaves at the
recording's end; `interactive` stays until you quit.

| Key | Action |
| --- | --- |
| Space | Pause and go on |
| `n` or `.`, `p` or `,` | One step forward or back, and pause |
| Right, Left | Seek 5 seconds of recorded time |
| Home or `g`, End or `G` | Go to the start or the end |
| `+`, `-` | Double or halve the speed, from 0.125 to 32 |
| `h` | Hide or show the position line |
| `q`, Esc, Ctrl+C | Quit |

The position line covers the terminal's last row. It says how far the replay is in
recorded time, and at which step and speed.

A pause of the recording is waited for 2 seconds of recorded time at most, and
the position line says when one is shortened. `--idle-limit 0.5` sets another
limit, of 0.016 or more, and `--idle-limit none` keeps every pause.

A terminal smaller than the recorded one shows the upper left part. Images are not
shown.

### What is shown

The replay shows what the attached client displayed. When several clients were
recorded and none owns the recording, `--view-client` chooses one.

A recording made without an attached client has only the output of its panes. One
pane is shown then: the one with the most output, or the one `--pane` names, by
its number in the order of the panes' first output or by the first four or more
characters of its id. The replay does not
use the pane sizes that newer recordings hold with their layouts (`server-event`);
`bmux playbook from-recording` does. bmux assumes 80x24, and `--size 120x40` sets
another; with the wrong size, lines wrap in the wrong places. `--pane` and `--size`
also show a single pane when there is a display.

## Compare two recordings

```sh
bmux recording replay first --mode verify --compare-recording second
bmux recording verify-smoke first --compare-recording second
```

This compares what the panes wrote, pane by pane in the order of their first
output. Times, ids and how the output was split into events are not compared: they
differ between any two recordings. The first difference is shown with its time in
both recordings. `verify-smoke` prints JSON.

| Exit code | Meaning |
| --- | --- |
| 0 | The panes wrote the same |
| 1 | They differ |
| 2 | An error, or nothing to tell by: neither recording has pane output, or no difference was found and one is not complete |

A recording that was interrupted, that failed or that still runs is not complete. A
warning says so. An error before the command runs, such as a broken bmux
configuration, exits with 1. The JSON's `result` is `PASS`, `FAIL` or `UNDECIDED`,
the words the replay command prints.

Without `--compare-recording`, only the order of the recording's events is
checked, and the command exits with 1 when it is wrong.

## Export to asciicast

```sh
bmux recording export demo --output demo.cast
asciinema play demo.cast
```

The file is [asciicast v3](https://docs.asciinema.org/manual/asciicast/v3/), which
needs asciinema 3 or later. It holds the recorded screens, resizes included, with
their real times: limit pauses when playing, with `asciinema play
--idle-time-limit 2`. Input and images are left out. Only you can read the file:
it holds everything that was on the screen. `--format asciicast` writes
the format whatever the file is called, and `--pane`, `--size` and
`--view-client` work as for a replay.

See [Images](images.md) for GIF and video exports.
