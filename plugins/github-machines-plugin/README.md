# bmux_github_machines_plugin

Lends [GitHub Actions](https://docs.github.com/actions) runners to
[`bmux machine`](../machines-plugin/README.md). It uses the installed `gh` command and its sign-in.

```text
bmux github-machines init OWNER/REPOSITORY   # once: adds .github/workflows/machine.yml
bmux machine create work --provider github --hours 3
bmux machine shell work                      # the checkout is in the home directory
bmux machine delete work
```

- **The workflow is yours.** `init` commits it to the default branch unless there is one already, and
  never changes yours. Edit it to install tools or to change `permissions`, which decide what Git may do
  there: `contents: write` lets the machine push to that repository. `bmux github-machines workflow`
  prints the original.
- **bmux** must be installed there for `open`: add a step that installs it to the workflow, before the
  one that opens the way in. `shell` and `run` need nothing.
- **Limits.** A machine lasts at most 6 hours, set when it is created, and keeps nothing afterwards: push
  what you want to keep. It cannot be stopped, started, extended or copied. Machines count towards your
  account's Actions minutes and its limit of jobs at once; when that is reached, a new one waits.
- **Size** is a runner label, such as `ubuntu-24.04`, `ubuntu-24.04-arm` or `macos-15`.
- **Connection.** Runners take no incoming connections. The workflow starts an SSH server that accepts
  only this computer's key, and [dumbpipe](https://github.com/n0-computer/dumbpipe) carries the
  encrypted SSH connection, directly or through the public relays of its makers. Both ends run the
  same pinned build, checked against its checksum.
- **Public repositories.** Everyone can read a run's log and files. They hold the machine's name, its
  address and its public keys, none of which let anyone in.
- GitHub's terms allow Actions only for work on the software of the repository it runs in. Choose a
  repository that you work on with these machines.

The key, the chosen repository and dumbpipe are in `~/.local/share/github-machines`, which
`bcode machine` shares.
