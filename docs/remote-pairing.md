# Remote access and pairing (experimental)

> **Experimental.** Remote access is being rebuilt (see
> `docs/development/remote-access-architecture.md`). Formats and commands may
> change; pairings made with earlier versions do not carry over.

Pair a device once, then `bmux connect desktop` gives the same attach as
running `bmux` on the desktop. Only the host runs a bmux server. The connecting
device needs no server, account or port forwarding: the two machines talk over
[Iroh](https://iroh.computer) (QUIC), directly when they can and through a
relay otherwise.

## Pair a device

On the host, enable hosting once (it stays enabled across restarts):

```sh
bmux remote enable
```

Then open a pairing session:

```sh
bmux remote pair                     # full access
bmux remote pair --role view-only    # watch only
bmux remote pair --name laptop       # name the device yourself
```

`remote pair` prints `Pairing link: bmux-pair:…`, the same link for phones
(`Phone link: https://bmux.dev/p#…`), a QR code of the phone link and the
first
12 characters of the host key, then waits. The link carries the host key,
address hints and a 256-bit secret. It works once and expires after 10 minutes.
Treat it as a secret: share it privately, never in an issue, recording or log.

The phone link keeps the link in its fragment (after `#`), which a browser
never sends to a server. The bmux Android app opens it as a verified App Link
(no chooser another app could answer), or scans the QR code itself with Scan
QR. A phone without the app opens the static `bmux.dev/p` page, which explains
how to install it and offers the `bmux-pair:` form. Both forms work anywhere a
pairing link is asked for, `bmux connect --pair` included.

On the other device:

```sh
bmux connect --pair                          # saves the host under its name
bmux connect --pair --name desk              # choose the saved name
bmux connect --pair --device-name work-mac   # what the host owner sees
```

Paste the link at the `Pairing link (input hidden):` prompt. The device proves
it holds
the link's secret, and both sides show the same phrase:

- the device prints `Verify on the host: xxxx-xxxx-xxxx-xxxx`;
- the host prints `Compare this phrase on the other device: xxxx-xxxx-xxxx-xxxx`
  and asks to approve.

Approve only when the phrases match. The device then prints
`Paired. Saved host: <name>` and attaches.

Pairing dials the host over the route its link names (the host's primary
relay and addresses). When that route fails (the host or its relay cannot be
reached; a refusal is final), the device tries once more through its standby
relay, bmux's under `auto`, where the host has an endpoint too, and prints
`Paired through the bmux relay <url> (the primary route failed: ...)`.

### Pairing from a program

A program that controls both machines, over SSH for example, can pair them.
With `--json` both commands print one JSON object per line and ask nothing:

```sh
bmux remote pair --json              # on the host
bmux connect --pair --json --name desk   # on the device; does not attach
```

1. The host prints `{"event":"link","link":"…"}`. Write the link to the device
   command's standard input, never to its arguments or a log.
2. The device prints `{"event":"phrase","phrase":"…"}` and the host
   `{"event":"request","device_name":"…","phrase":"…"}`.
3. Write `yes` to the host command's standard input only when the phrases are
   equal. Anything else rejects the device and ends the session.
4. Both print `{"event":"paired",…}` and exit; the device's has the saved
   `alias` and `host_key`.

[`bmux machine`](../plugins/machines-plugin/README.md) pairs remote machines
this way.

### How the phrase works

The phrase is derived from the host key, the device key, the link secret, the
requested role and the protocol version, so a copied link used from another
device shows a different phrase. The host refuses a session after five wrong
proofs and holds at most four waiting requests.

## Connect

```sh
bmux connect desk            # attach to the host's sessions
bmux connect desk work       # attach to session `work`
bmux --target desk list-sessions
```

Every attach feature works, because it is the normal attach running over a
stream of the QUIC connection. One endpoint and one connection per host are
shared by every client in a process.

## Run commands on a host

```sh
bmux remote exec desk uname -a
tar -c src | bmux remote exec desk tar -x -C work       # copy there
bmux remote exec desk cat work/out.bin > out.bin        # and back
```

`bmux remote exec [OPTIONS] HOST [--] COMMAND [ARG]...` is to a host what
running a command is here:

- The program gets exactly the arguments given: no shell reads them. For a
  shell, run one: `bmux remote exec desk sh -c 'cd work && make'`. Options of
  bmux come before the command. Arguments are UTF-8.
- Standard input, output and error are streams of bytes, passed on as fast as
  the other side takes them, and the end of the input arrives there. For a
  shell or a full-screen program there is `--terminal` (below).
- `bmux remote exec` ends with the command's exit code, or 128 and the signal
  that ended it. 127 means that there is no such program, 126 that it could not
  be started, and 255 that bmux itself failed: the host was not reached, does
  not let this device run commands, or the connection was lost. A command may
  end with these codes too; `--result` tells them apart.
- Ctrl-C (or SIGTERM, SIGHUP) goes to the command and everything it started
  there. What is left after 5 seconds is killed, a second Ctrl-C kills it now.
  On a Windows host only the command itself is ended, not what it started, and
  its code is 1.
- When the connection is lost for good, the host ends the command the same way,
  within a minute. Short breaks are bridged. A command that ends by itself leaves alone what it
  started, so long work is detached there, with `setsid`, `systemd-run` or
  `nohup`, and looked after by later commands.
- When the host's bmux ends, its commands end, as the programs in its panes do,
  also when it is killed: a small shell process beside each command sees to that,
  and kills after 5 seconds what will not end. On a Windows host there is none:
  what a killed bmux was running goes on there.
- What bmux may not signal, such as a program of another user (`sudo`), it can't end.
- `nohup bmux remote exec … &` goes on after a logout, as any program does.

| Option               | Does                                                                         |
| -------------------- | ---------------------------------------------------------------------------- |
| `--terminal`         | gives it a terminal there, which this one stands in for                      |
| `--key KEY`          | refuses unless the host has this key (see "Which hosts")                     |
| `--dir DIR`          | runs it there; otherwise in the home directory                               |
| `--env NAME=VALUE`   | sets a variable for it; repeatable                                           |
| `--env NAME`         | passes on this process's own value, which no list of processes then shows    |
| `--id ID`            | names the run, for `bmux remote result`; an id runs only once                |
| `--result FILE`      | writes how it ended as JSON, also when bmux failed                           |

Paired hosts are asked through the bmux running on this device, over one
connection that stays (and a second when many run at once): only the first command waits for it. Without it each
command makes its own. A host serves up to 256 streams (commands and forwarded
connections) at once and a device has up to 38 open to it; one more is refused, not queued.

### With a terminal

```sh
bmux remote exec --terminal desk bash -l          # a shell
bmux remote exec --terminal desk vim notes.txt    # a full-screen program
```

With `--terminal` the command gets a terminal of its own on the host, which has
the size of this one and follows it. `TERM`, `COLORTERM` and `TERM_PROGRAM` are
those of here (`--env` sets others, such as `--env LANG`); a host that does not
know this kind of terminal says `xterm-256color` instead. All that is said above
and below of commands holds for these too, but:

- What is typed goes there as it is. So Ctrl-C ends the program there, Ctrl-Z
  stops it there, and none of them means bmux.
- Output and errors are one stream, on standard output.
- The command ends when the program that was started ends, as a terminal's window
  closes with its shell. What still has the terminal then is hung up on. What a
  shell put in the background stays, as over SSH: it only has no terminal any more.
- When the local bmux is told to end (SIGTERM, SIGHUP, SIGINT, SIGQUIT), its window
  is closed or the connection is lost for good, the terminal there is hung up, as when
  a window closes, and what is left after 5 seconds is killed. The exit code is most often 129.
- When the host does not answer for about 8 seconds, bmux says so and goes on
  waiting; Ctrl-C then ends bmux, with 255. When it answers again, what was typed
  arrives and the program draws itself again. Of more than 256 KiB (a large paste)
  the rest is dropped, to the end of the paste, and bmux says so.
- A bmux that was stopped (`kill -STOP`) and goes on takes the terminal again, with the
  size it has by then.
- However it ends, also if bmux itself panics, the terminal here is as it was: raw
  mode ends, and what the program left on (the alternate screen, the mouse, keyboard
  modes, bracketed paste) is switched off. A bmux that another signal ends at once, such as `kill -9`, can't do that;
  `reset` does.

It needs a terminal here, for both input and output, and ends with 255 if there
is none (`why` is `no-terminal`). `ssh -t` goes on without one, but then output and
errors come mixed, or a program waits for keys that nobody can type: whoever wants a
command without a terminal leaves `--terminal` out. A bmux on the host that is
older than this says nothing of terminals: `why` is `too-old`, and nothing ran. From
Windows it does not work yet; to a Windows host it does.

A terminal is not kept: for one that outlives the connection, and that several
devices see, use `bmux connect`.

### Which hosts

`bmux remote hosts` lists every host by the name that all commands take,
whoever knows it: paired hosts, and what plugins add, such as the computers of
`bmux machine add` over SSH. Members of a cluster are paired hosts of each
other. If two have one name, the paired one keeps it and the other is
`ssh:NAME`; `SOURCE:NAME` always works.

A name can come to mean another computer: after `rename`, or when one is
forgotten and another paired by its name. Whoever decided by the key, say to send
a secret there, names the computer by it: in place of HOST, `bmux remote exec`
and `bmux remote result` take the `host_key` that `bmux remote hosts --json` gives,
or `--key KEY` beside the name. Any other computer is refused before anything is
sent, and the connection itself is only made to the one that has the key. 64
hexadecimal digits always mean a key, never a name.

Hosts over SSH have no key here (`host_key` is `null`): `ssh` checks them by its
own `known_hosts`, and bmux knows only the address that was added. With `--key`
they are refused (`why` is `no-key`), so what may only go to a known computer
goes to a paired one.

`bmux remote hosts` shows what is known without waiting. `--check` asks every
host at once and takes at most 8 seconds. Hosts of plugins need bmux to run on this
device; paired ones do not.

A host over SSH needs bmux installed, as an account there would start it, and
nothing else: no pairing, and no server running. `ssh` must log in without
asking. Every command starts an `ssh`; `ControlMaster` in `~/.ssh/config` makes
those after the first quick.

### Who may

Running commands is a right of its own that the host's role grants: `full` has
it, `view-only` never does. A device with `full` can already type into a shell
on the host, so withholding commands from it would look safer and not be. It is
a separate question to the permissions plugin all the same, asked anew for each
command, so that a role between the two can answer it differently. An owner who
wants no device to run commands sets `remote.commands = false`; that ends
nothing that a `full` device can do in a pane.

Taking the role away, revoking the device or `bmux remote disable` ends the
device's running commands.

The host's `bmux remote log` names each command's program (`git`, never its
arguments, variables or data), the device, when and how it ended, and those
that were refused.

### Use it from a program

List, once or now and then:

```sh
bmux remote hosts --json
```

```json
{
  "hosts": [
    {
      "name": "desk",
      "source": "saved",
      "how": "paired",
      "last_path": "direct",
      "online": true,
      "system": "linux",
      "processor": "x86_64",
      "version": "0.0.1",
      "may_run": true,
      "terminal": true,
      "known_at": 1767225600,
      "host_key": "…",
      "role": "full",
      "problem": null,
      "why": null
    }
  ],
  "complete": true,
  "problems": []
}
```

`null` means not known. `online` is true while this device is connected to the
host, and false only after `--check` found it so. `system`, `processor`,
`version`, `may_run`, `terminal` (whether its bmux knows `--terminal`) and `role` are
what the host last said (at `known_at`, Unix seconds): after `--check`, or any
command. An older host does not say the role: it is the one from pairing then.
`problem` says for people why `--check` got no answer, and `why` for programs:
`too-old` (update bmux there), `not-installed` or `unreachable`; others may
come. `complete` is false if some plugin
could not list its hosts, for the reasons in `problems`. New fields may appear.

Run, with an id of your own and a file for the result:

```sh
bmux remote exec --id build-42 --result result.json desk -- cargo test
```

`result.json` has `host`, `id`, `state` and what belongs to it:

| `state`       | Means                                                  | Also                                   |
| ------------- | ------------------------------------------------------ | -------------------------------------- |
| `exited`      | the command ended by itself                            | `code`                                 |
| `signalled`   | a signal ended it                                      | `signal`                               |
| `unknown`     | nobody saw how it ended: it may still run              | `message`                              |
| `not-started` | the host refused; it never ran                         | `why`, `message`                       |
| `unreachable` | the host was not reached; it never ran                 | `why`, `message`                       |
| `lost`        | the connection was lost: it may have run, or still may | `message`                              |

`why` is `not-allowed`, `turned-off`, `id-used`, `no-program`, `not-started`,
`unavailable` (the host can't keep its record of commands: a full disk, say),
`invalid` or `other`; with `--terminal` also `no-terminal` (there is none here)
and `too-old` (the host knows none). For `unreachable` it is as in the list of
hosts, `unknown-host`, `ambiguous` (several have that name), `other-host` (it does not
have the key you gave) or `no-key` (you gave one, and bmux knows none of this host). No
file means that `bmux remote exec` itself was killed, or that its options were wrong.

After `lost`, or no file, ask the host:

```sh
bmux remote result desk build-42 --json
```

It answers with the same states, `running` or `none` (nothing by that id ran, so
it is safe to start it by that id; the exit code is 1), with `started_at`, `ended_at` and `stopped`:
`asked` or `connection-lost` if the host was ending the command, and why.

`unknown` means that the host's bmux was killed first, or that it could not end the
command, as with `sudo`. Look whether it still runs before you start it again. Each
device sees only its own. The host remembers its newest 1000.

For a tool that wants a program to which it adds one shell line, as it does for
`ssh HOST`:

```sh
bmux remote exec desk -- sh -c 'cd work && git status'
```

## Roles and devices (on the host)

| Role        | Can                                                                     |
| ----------- | ----------------------------------------------------------------------- |
| `full`      | observe, type, run commands, change the runtime (acts as the host user) |
| `view-only` | observe only                                                            |

Owner-local operations (pairing, enabling or disabling hosting, revoking,
changing roles, plugin and configuration management, stopping the server) are
never reachable from a paired device, whatever its role.

```sh
bmux remote list                      # paired devices
bmux remote role laptop view-only     # takes effect on the next request
bmux remote revoke laptop             # closes its connections now
bmux remote status                    # hosting, host key, devices, live connections
bmux remote log                       # audit log: pairings, connections, commands
bmux remote disable                   # stops hosting and closes every remote connection
bmux remote reset                     # new host key; revokes every device
```

A revoked device is refused right after the QUIC handshake when it reconnects,
and is told that it was revoked.

`remote reset` makes the machine a new host. Use it on a machine whose disk was
copied from another: the copy has the original's host key and paired devices, so
each could stand in for the other until one of them is reset. Devices that saved
the old key refuse to connect until they forget this host and pair again.

## Status, diagnosis and the audit log

`bmux remote status` (add `--json` for scripts) shows:

- whether hosting is on, and why: `remote enable` / `remote disable` (the CLI
  opt-in), `config: auto_start`, `config: allowed`, `config: prohibited`
  (`allow_full_runtime_ingress = false`), or `default` (off);
- this machine's host key (its endpoint id) and bound addresses;
- the relay mode, the home relay, whether it is connected, and its latency;
- paired devices with role, state and when each was last seen (`connected`
  while it has a live connection);
- live remote connections with their path (`direct` or `relay`) and RTT, and,
  when a connection has more than one open path, each path with its own RTT;
- each live link (a connection over every relay route at once) with its
  routes, this host's own route decisions and the client's (the client leads
  the link: which route it chose, every candidate's score by criterion, and
  for a switch the route it left, the one it took and why), switches, the
  evidence for each throttled route (its rates, round trip, hold and strikes),
  and the streams it carries by kind: session streams and forwarded
  connections (`bmux ports forward`, the gateway), each with how many are
  open and the bytes each way. Forwarded connections ride the link when both
  sides have it, so they survive the link changing routes; against a host
  without links, or one that takes no forwards on them, they use their own
  `bmux/forward/1` connection;
- this device's key and the hosts it has saved.

It also works without a running server: it then shows what this machine stored
(the hosting choice, host key and paired devices) and the saved hosts, and
creates nothing.

`bmux remote doctor <host>` (on the connecting device; `--json`,
`--timeout SECS`) checks a saved host step by step and times each step:
`resolve` (the saved host and this device's key), `endpoint`, `relay`, `dial`,
`handshake` (proves the pinned host key; shows the path and RTT), `hello` (the
host admits this device), `round-trip` (one typed call), `path` and
`latency`. Every connection starts on the relay and moves to a direct path once
hole punching succeeds, usually within a few seconds, so `path` watches for up
to 5 seconds and reports `relay -> direct after 1.4s`, `direct`, or `relay
only` (a symmetric NAT or a firewall blocking UDP keeps it on the relay; it
still works, with the relay's latency), followed by every open path and its
RTT. `latency` times five typed round trips on the settled path; QUIC's own RTT
estimate lags on a connection that has been mostly idle. iroh uses a working
direct path even when the relay's RTT is lower. It stops at the first failure
and names it:

| Failure                | Meaning                                                                       |
| ---------------------- | ----------------------------------------------------------------------------- |
| `unknown_host`         | no saved host by that name (`bmux remote hosts`)                              |
| `host_offline`         | nothing answered: the host is off, unreachable, or has remote access disabled |
| `relay_unreachable`    | this device reaches no relay and the host's direct addresses did not answer   |
| `host_key_changed`     | the host presents a different key than the pinned one                         |
| `device_revoked`       | the host revoked this device; pair again                                      |
| `device_not_paired`    | the host does not know this device                                            |
| `incompatible_version` | the host speaks a different remote protocol; update bmux on both machines     |

It exits non-zero on a failure, needs no local server, and changes nothing.

`bmux remote log [--limit N] [--json]` (on the host) lists the newest audit
events, oldest first: `paired`, `pair-rejected`, `revoked`, `role-changed`,
`connected` (with path and RTT), `disconnected` (with why and how long) and
`refused` (an unpaired or revoked device), each with the time, device name and
key, and role. Each command a device ran is a `command` event with its program,
its id and how it ended (from a record of its own, the newest 1000). The log keeps the newest 1000 events in the trust store,
holds no secrets (no pairing links or phrases), records at most 20 refusals a
minute, and can be read without a running server.

## Saved hosts (on the connecting device)

```sh
bmux remote hosts
bmux remote rename desk desktop
bmux remote forget desktop
bmux remote status                    # also lists saved hosts and this device's key
bmux remote doctor desktop            # why can't I connect?
```

These never need a server; with one, `remote hosts` also lists what plugins
know ([Which hosts](#which-hosts)). `forget` only removes the host from this device; the
host still lists the device until its owner runs `bmux remote revoke`.

If a saved host answers with a different host key, the connection stops with
an error: the host's key was reset, or something else answers at its address.
Forget it and pair again if the reset was intended.

## Settings

In `bmux.toml`, under the connections plugin:

```toml
[plugins.settings."bmux.connections".remote]
# Hosting is off until `bmux remote enable`. `false` forbids it outright.
# allow_full_runtime_ingress = false
# Bind only this address (host listener and the connecting endpoint).
# bind_addr = "0.0.0.0:7842"
# Extra addresses to advertise in pairing links, for example a port forward.
# external_addrs = ["203.0.113.7:7842"]
# Start hosting with the server (needs allow_full_runtime_ingress = true and
# a fixed bind_addr).
# auto_start = false
# Let paired devices with the full role run commands (`bmux remote exec`).
# commands = true

[plugins.settings."bmux.connections".remote.relay]
mode = "auto"             # iroh's public relays (n0), moving to bmux's relay
                          # (use1.relay.bmux.io) when they fail this machine
# mode = "n0"             # iroh's public relays only ("default" also means this)
# mode = "bmux"           # bmux's relay only, without n0's address lookup
# mode = "custom"         # your own relays (HTTPS; plain HTTP only on 127.0.0.0/8 or ::1)
# urls = ["https://relay.example.com"]
# mode = "disabled"       # direct connections only
```

## Where things live

- Host key: `<state dir>/connections/host.key` (one per machine and user; only
  one runtime hosts at a time).
- Device key: `<state dir>/connections/devices/<profile>.key`.
- Paired devices and the audit log (host): `<state dir>/connections/trust.redb`.
- Saved hosts (device): `<state dir>/connections/known-hosts/<profile>.json`.
- Whose device key and saved hosts to use, if not its own:
  `<state dir>/connections/pairings.json`. Bterm writes it (see
  [its configuration](bterm-configuration.md#paired-computers)).

All of these are owner-only. Keys and link secrets never appear in listings,
logs or errors.

## Testing

The end-to-end acceptance tests drive real host and client processes over
loopback:

```sh
cargo nextest run -p bmux_cli --test remote_access
```
