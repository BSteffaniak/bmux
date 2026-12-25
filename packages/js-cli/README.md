# bmux_js_cli

The command line of `bmux js`, a script runner on bmux's own JavaScript engine.
It needs no daemon, configuration or terminal; `bmux-js` is the same as a
program of its own.

```sh
bmux js FILE [ARGS…]        # or: bmux js run FILE [ARGS…]
bmux js -e CODE [ARGS…]     # run code
bmux js -p CODE [ARGS…]     # run code and print its value
```

What scripts can use is described in [`bmux_js_host`](../js-host/README.md).

| Option                 | Bounds                                      |
| ---------------------- | ------------------------------------------- |
| `--max-heap MB`        | memory (1024 MB by default, 0 for no bound) |
| `--time-limit SECONDS` | the whole run, waiting included             |
| `--turn-limit SECONDS` | running without returning to the event loop |

Options go before the file: everything after it belongs to the script.

| Exit code |                                                                                                   |
| --------- | ------------------------------------------------------------------------------------------------- |
| 0         | the script ran to its end, unless it set `process.exitCode` or called `process.exit`              |
| 1         | an uncaught exception, an unhandled rejection, a syntax error, a missing file or the memory bound |
| 2         | wrong arguments                                                                                   |
| 13        | the main module awaits something that never happens                                               |
| 124       | a time limit                                                                                      |
| 141       | the reader of standard output is gone                                                             |

Reports go to standard error, with the stack trace.
