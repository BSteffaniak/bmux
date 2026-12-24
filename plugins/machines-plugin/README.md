# bmux_machines_plugin

Remote machines for bmux. Create one, then attach to bmux on it as to any other
[saved host](../../docs/remote-pairing.md):

```sh
bmux machine create work        # wait until it runs
bmux machine open work          # pair this computer the first time, then attach
bmux machine list
bmux machine extend work --hours 8
bmux machine stop work          # its disk is kept
bmux machine start work
bmux machine shell work         # a plain shell, without bmux
bmux machine run work 'df -h'
bmux machine delete work        # with its disk, and forgets the saved host

bmux machine add user@host      # a computer you already have, over SSH
```

A machine stops by itself after two hours unless `--hours` says otherwise.
`create --copy-of base` copies another machine's disk, `--size` is the
provider's name for a size, and `--provider` is needed only when several are
ready. The commands need a running local bmux server.

## Opening a machine

bmux must be installed on the machine, on the `PATH` of a login shell. Build it
there as the [main README](../../README.md) describes. The simplest way to have it
everywhere is to do this once and create the other machines with `--copy-of`.

The first `open` runs over the provider's own authenticated way in. It starts
bmux on the machine, enables remote access there, and pairs this computer. It
controls both ends, so it compares the two pairing phrases itself and approves
only equal ones; different phrases end the pairing with nothing approved. The
one-time link only travels over the standard input and output of the two
processes. Later opens connect directly, as `bmux connect work` does.

Other computers pair with the same machine in the same way, by opening it.

A machine that another tool made can be opened and managed too, when its
provider lists it. Its host is saved with an underscore for each character that a
saved host's name cannot have: `v1.2` as `v1_2`.

## Identities

A saved host is trusted by its host key, and a machine's name is not enough to
tell machines apart:

- **Copies.** A copied disk contains the original's host key and its paired
  devices. The machine keeps a note of which machine it is
  (`~/.local/state/bmux-machines/identity`). When the note does not match, as on
  a copy or before the first `open`, `bmux remote reset` revokes every paired
  device and creates a new host key. `create --copy-of` does this at once, and
  `open` does it before pairing. Everything else on the disk is copied as it is,
  including any credentials.
- **Computers you added.** They keep the host key and the paired devices they
  have. `delete` only forgets them.
- **Recreated machines.** When the name now belongs to another machine, `open`
  forgets the earlier saved host and pairs again.
- **Someone else's name.** A saved host that this plugin did not make is never
  replaced or forgotten: `create` and `open` ask to rename it first.
- **A changed host key on the same machine** is refused, as for every saved host.
  If you changed it yourself, run `bmux remote forget NAME` and open it again.

## Providers

A provider is a plugin that contributes to this plugin's `provider` extension
point (see [`machines-plugin.bpdl`](../machines-plugin-api/bpdl/machines-plugin.bpdl)):

```text
import machines = bmux.machines;
contribute machines.provider@1 { id: "cloud", name: "Cloud", existing: false }
```

It implements the point's generated `Behavior`. A service that cannot stop,
start or copy machines answers those with `unsupported` and a reason for the
user. One for computers that already exist sets `existing`, and `add` uses it
instead of `create`. `reach` returns a local program that runs one more argument, a POSIX shell
command line, on the machine with its input and output passed through; pairing,
`shell` and `run` need nothing else.

Bundled are [boat.dev](../boat-plugin/README.md),
[GitHub Actions](../github-machines-plugin/README.md) and
[SSH](../ssh-plugin/README.md).
