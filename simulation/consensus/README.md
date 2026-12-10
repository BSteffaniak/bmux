# consensus

Model checks bmux's owned consensus engine
(`bmux_cluster_plugin::consensus_engine`)
with `simvar::explore`. The model runs real engines; each node's durable store
changes
only when a persistence effect completes, so a crash recovers exactly what was
durable.

```bash
cargo sim consensus                 # exhaustive search, then random walks
cargo sim consensus --walks-only    # random walks only
SIMULATOR_SEED=7 cargo sim consensus --walks-only   # reproduce a walk run
```

The exhaustive search is depth-first: it keeps a fingerprint per visited state
and the states on the current path, so it runs in tens of megabytes. (A
breadth-first frontier holds whole states, kilobytes each: earlier bounds took
over 14 GB by their first million states and never finished.) Its bounds are
small enough to be searched completely (about 390 thousand states fault-free,
1.6 million with a crash and a lost message), and the check fails if a search
does not exhaust its bounds within 5 million states, so a model change that
grows the space reports it instead of exhausting memory.

Checked on every explored state: election safety, state machine safety (no index
is
ever committed with two identities), log matching, leader completeness, commit
and
apply within the log, and that no node stops. Liveness examples: a proposal
commits,
and (in walks) a learner is promoted through joint consensus.

`SIMULATOR_EXPLORE_MAX_STATES`, `_MAX_DEPTH`, `_THREADS`, `_WALKS` and
`_WALK_SEED`
adjust the checker; a failing walk prints the seed that replays it alone.
