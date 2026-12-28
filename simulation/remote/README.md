# remote

bmux's remote access on the simulated network: a real server with the
permissions and connections plugins on one machine, and one to three devices on
others, each with its own runtime and connections, over `switchy_p2p`'s
simulated endpoints and relays instead of iroh's.

```bash
cargo sim remote                 # a fleet of random runs
cargo sim remote --regression    # seeds that once found something
cargo sim remote --check         # is everything it links deterministic?
cargo test --manifest-path simulation/Cargo.toml -p remote

# One run, with what each machine did, and bmux's own logs
REMOTE_SIM_LOG=bmux=debug SIMULATOR_RUNS=1 SIMULATOR_SEED=1 cargo sim remote
```

In a run the devices pair (or are turned down), read and write, run commands
that they stop, leave or lose, leave, restart,
and are given other roles or revoked, while the host is killed or loses power
and links and relays fail. Then everything is mended. It checks that:

1. the host always starts again and still hosts;
2. a paired device stays paired, whatever was interrupted;
3. a device that is not paired, or is revoked, gets nothing;
4. a view-only device changes nothing, and is told so;
5. each device gets the answers to its own requests;
6. once mended, every device gets what its standing allows;
7. the host stops when asked;
8. every simulated thread ends with the run;
9. a command (`bmux remote exec`) runs once at most, and only for a device that
   may run some;
10. a device that sees a command end has all its output and its code, and of one
    whose connection it lost, the host tells what really became;
11. no command outlives the connection it was run on.

`tests/conformance.rs` runs `switchy_p2p`'s conformance suite between two
machines, the same one `rt::quic` passes natively over iroh, and checks that
machines that cannot reach each other meet at a relay, and that fallback relays
join.

`tests/trust.rs` runs the start of a host and its trust store
(`packages/remote-transport`) on a simulated disk, through power cuts and kills
at any operation: acknowledged pairings, revocations and roles stay, an
interrupted change happens whole or not at all, and the host keeps its key and
can always start again.
