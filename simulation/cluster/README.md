# cluster

Clusters of bmux hosts on the simulated network: two to four machines, each with
a disk of its own and a real server with the permissions, connections and
cluster plugins, over `switchy_p2p`'s simulated endpoints and relays instead of
iroh's.

```bash
cargo sim cluster                 # a random run
cargo sim cluster --regression    # seeds that once found something
cargo sim cluster --check         # is everything it links deterministic?

# One run, with what each machine did, and bmux's own logs
CLUSTER_SIM_LOG=bmux=debug SIMULATOR_RUNS=1 SIMULATOR_SEED=1 cargo sim cluster
```

In a run one machine founds a cluster with `bmux cluster create`, and the others
join it with the invites `bmux cluster invite` prints. Meanwhile their owners
create workspaces and read the cluster's state on any member, some leave and
join again, machines are killed or lose power, and links and relays fail. Then everything is mended. It
checks that:

1. a change a member acknowledged is in every read that starts after it;
2. reads never go back;
3. a revision is the same state on every member;
4. a machine keeps its identity and its cluster through every restart;
5. once mended, every machine can join, and every member serves and agrees;
6. a machine that left the cluster is not served its state;
7. a host stops when asked;
8. every simulated thread ends with the run.

A run is minutes of simulated time on several whole hosts, so it takes seconds
to tens of seconds: fleets are smaller than the other simulations'.

`consensus` and `consensus-cluster` check the consensus engine and its storage
on their own, with many more schedules a second.
