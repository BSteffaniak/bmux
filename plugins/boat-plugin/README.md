# bmux_boat_plugin

Offers [boat.dev](https://boat.dev) machines to
[`bmux machine`](../machines-plugin/README.md). It uses the installed `boat`
command and its sign-in: install it, run `boat login`, and restart the bmux
server if it was started without `boat` on its `PATH`.

- Machines carry the label `machine=managed`. `bcode machine` uses the same
  label, so both tools show and manage the same machines. Other sandboxes of the
  account are neither shown nor changed.
- They are made with `--no-env`, so the account's stored secrets never reach
  them.
- A copy is a fork. boat reports it ready while its disk is still arriving, when
  everything on it is slow; bmux waits for the disk.
- Sizes are boat's: `small`, `default`, `large`, `xlarge`.
- boat keeps a stopped machine's disk for a limited time.
