# bmux_ssh_plugin

Makes a computer you already reach with `ssh` one of your
[`bmux machine`](../machines-plugin/README.md) machines. It uses the installed
`ssh` command with your own `~/.ssh/config`, keys and agent.

```sh
bmux machine add me@studio.local       # called "studio.local"
bmux machine add build-box --name big  # a name from ~/.ssh/config works too
bmux machine open big                  # pair over SSH the first time, then attach
bmux remote exec big make test         # run a command there, without pairing
bmux machine delete big                # off the list; the computer keeps everything
```

- bmux must be installed there for `open`; `run` and `shell` only need `sh` and
  `base64`. Any login shell works.
- `open` enables remote access there and pairs this computer. The host key and
  devices that are already paired with it stay.
- A computer that asks for a password or a host key confirmation is listed as
  running and works in `run` and `shell`, which can ask you. Use a key for `open`.
- `bmux remote hosts` lists these computers, and `bmux remote exec` runs commands
  on them; that needs bmux there and a login without questions, but no pairing.
- bmux cannot create, copy, start or stop these computers, nor set when they
  stop.
- The list is in `~/.local/share/ssh-machines`, which `bcode machine` shares.
