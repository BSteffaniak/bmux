# bmux_cluster_plugin

Bundled server clusters plugin for bmux.

## Quick start

On the first machine:

```sh
bmux cluster create home
```

This turns on remote hosting (so members can reach the machine), creates the
cluster `home`, and makes this machine its first member (voter, worker and
ingress), named after its host name (`--node-name` to choose another).

To add a machine, run on any member:

```sh
bmux cluster invite
```

It prints a one-line `bmux cluster join bmux-invite-v1:…` command, valid once
for 10 minutes, and waits. Run that command on the new machine. The invite
pairs the new machine with the issuer (the waiting `cluster invite` approves
it), enrolls it as a voter, worker and ingress, and every member then trusts
it: members save each other as hosts and admit each other's devices from
committed membership, so no machine pairs with every other by hand. Treat an
invite like a password.

Then, from any member:

```sh
bmux cluster workspace create dev --attach   # first pane runs on a worker, in its shell
bmux cluster workspace list
bmux cluster workspace attach dev            # or: bmux attach cluster://home/dev
```

`--on <node>` picks the member for the first pane, and `--program P --arg A`
runs a program instead of the worker's shell. Without `--on`, the pane goes to a
member the leader can reach now; a member named with `--on` whose health is
unknown is used with a warning.

A launch whose member cannot start it now stays queued, and starts once the
member can. To cancel it, or to clear a workspace whose launch failed:

```sh
bmux cluster workspace remove dev
```

A workspace whose pane started is not removed. Creating a workspace replaces one
of the same name whose launch failed.

The low-level commands below (`cluster init`, `cluster enrollment-token
create`, `cluster join <token> --issuer`) remain for automation.

`bmux cluster leave` undoes that trust: the leaving machine forgets every
saved host and device the cluster created once its leave commits, and the
others drop the leaver's after a short grace (a revoked member's at once).
Saved hosts and devices paired by hand are never touched.

## Overview

This crate owns the `bmux.cluster` plugin domain.

Current scope:

- Durable federation identity foundation: activation creates or validates a local Ed25519 node key; `NodeId` is the canonical public-key identity, and `cluster init` creates an idempotent persistent `ClusterId` through the generated `cluster-command/v1:init` service. Corrupt, future-version, or mismatched identity records fail closed without key rotation.
- Generated membership lifecycle commands: `cluster enrollment-token create`, `cluster join`, `cluster leave`, and `cluster members`. Enrollment tokens are issuer-signed, expire within the reviewed ten-minute maximum, are request-idempotent, and are single-use across node identities; same-node redemption is retry-safe. The candidate signs token-, endpoint-, identity-, and protocol-bound possession claims before redemption. Join rejects incompatible wire epochs, peer revisions, durable schema ranges, and mandatory feature sets before membership mutation, then persists an issuer-signed, expiring public membership credential while private keys remain local. Join routes generated redemption through the explicit `bmux.connections` endpoint and validates the issuer/member snapshot before local adoption. Leave uses a signed prepare/accept/commit transaction and preserves the local node key.
- Generated peer authentication: `cluster-peer-auth/v1` issues verifier-signed 30-second challenges bound to cluster, verifier credential, claimant audience, and nonce; the claimant verifies the verifier's active credential and signs the full challenge; the verifier checks the claimant's active credential and consumes the nonce durably. Join and remote leave orchestration require this challenge/prove/authenticate flow through `bmux.connections`, so the same plugin-owned authentication is transport-neutral. Replays, forged proofs, wrong audience, expiry, stale credentials, inactive members, and challenge tampering fail closed. Isolated two-server process tests prove the real join and leave path over paired Iroh devices.
- Durable node capability metadata separates the exclusive consensus role (`voter` or `observer-edge`) from independent `worker` and `ingress` grants. Initializers default to voter+worker+ingress; enrollment defaults to observer-edge+worker. Explicit grants are signed into enrollment tokens and validated before adoption. Legacy member records are migrated deterministically.
- Read-only cluster inventory and health checks (`cluster hosts/status/doctor`)
- Inventory sourced from `[plugins.settings."bmux.cluster"].clusters`
- Members are saved hosts: hosts this machine paired with (`bmux connect --pair --name <host>`), listed through the connections plugin's typed `saved-hosts-state` service. `local` is never a member.
- Readiness probes are read-only, single-attempt `hosting-state.status` calls on the saved host over the paired transport (`observe` class, so a view-only pairing suffices); `doctor` also checks the pinned host key and that hosting is enabled. A refusal is reported, never retried or replaced by a local fallback.
- `cluster up` creates/reuses `cluster-<name>` session and launches host-bound panes
- Partial-start semantics: unhealthy hosts are reported as degraded while healthy hosts still launch
- `cluster up` supports launch failure policy controls (`--retries`, `--on-failure=continue|abort|prompt`)
- `cluster events` shows connection lifecycle events (`--format text|json`, `--cluster`, `--target`, `--state`, `--since`, `--limit`); `--since` accepts `now`/`0`, unix ms, or relative durations like `15m`, `2h`, `1h30m`
- `cluster pane new` creates an ad-hoc host-bound pane via the generic pane launch API
- `cluster pane move` relocates a pane to a destination host and retargets pane naming
- `cluster pane retry` relaunches a host-bound pane by inferring target from pane naming convention
- Cluster pane target metadata is persisted in plugin storage for robust move/retry behavior
- Connection lifecycle state (`connecting/retrying/degraded/failed`) is tracked in pane metadata
- Panes transition to `ready` only after post-launch health verification succeeds
- `cluster pane retry` supports probe retry policy controls (`--retries`, `--on-failure=abort|continue|prompt`)
- `cluster pane new|move|retry` accept `--cluster` for deterministic gateway routing; in multi-cluster layouts, commands hard-fail when cluster inference is ambiguous
- Gateway overrides are available on cluster commands: `--gateway`, `--gateway-mode=auto|direct|pinned`, `--gateway-policy=balanced|aggressive|conservative`, and `--gateway-no-failover`
- Routed cluster commands support `--dry-run` to run real gateway probes/selection without executing the cluster operation itself (`--format text|json`)
- Routed/special gateway commands support `--why` for concise decision summaries in text and JSON (`decision_summary`)
- `cluster gateway status` reports effective gateway mode, candidate order, preferred gateway cache, cooldown state, and selected candidate hint (`--format text|json`)
- `cluster gateway explain` probes candidates and explains why selection would succeed/fail without mutating gateway runtime cache/cooldown state (`--format text|json`)
- `cluster gateway doctor` inspects gateway candidate health and emits actionable findings (`--format text|json`)
- `cluster gateway why` provides one-shot routing diagnosis, top actions, and recent history (`--format text|json`)
- `cluster gateway history` shows recent gateway routing decisions and observations (`--format text|json`, `--since <duration>`, `--limit <count>`, `--result`, `--reason`, `--candidate`, `--command`)
- `cluster gateway history-export` emits machine-friendly history output (`--format json|ndjson`)
- `cluster gateway history-clear` clears history for one cluster or all clusters (`--cluster`/`--all`, filter flags, `--confirm` for broad non-interactive clears)
- `cluster gateway reset` clears persisted gateway runtime state for one cluster (`--cluster`) or all clusters (`--all`)
- In multi-cluster setups, `cluster gateway status|explain` require explicit cluster selection (`--cluster` or positional cluster name)
- Cluster service interfaces are implemented for query/command/event-list integrations

## Failure Semantics

- `cluster up --on-failure=abort` stops launching additional hosts after the first terminal failure but preserves any panes already launched successfully.
- `cluster up --on-failure=continue` keeps launching remaining hosts and reports failed hosts as degraded.
- `cluster up --on-failure=prompt` and `cluster pane retry --on-failure=prompt` ask for retry/continue/abort decisions inside the attachment that ran them (a keybinding or the command palette). The attachment runs them on its kept cluster instance: the command returns at once, the launch runs on that instance's activation over the attachment's service route, asks through the attachment's prompt, and shows its outcome in the attachment's status line. Run from a shell, where nobody can be asked, `--on-failure=prompt` is refused; `abort` and `continue` work everywhere.

## Gateway Failover Mode

- Cluster commands can execute through a cluster member gateway before orchestration runs. This is intended for topologies where private cluster members are reachable from peers but not directly from the caller machine.
- `gateway_mode` defaults to `auto` for each cluster:
  - `auto`: try gateway candidates in order until one succeeds.
  - `direct`: run locally (no gateway indirection).
  - `pinned`: require a single configured `gateway_target`.
- In `auto`, candidates come from `gateway_candidates` when provided; otherwise they fall back to cluster `targets`.
- If every gateway candidate fails, cluster command execution hard-fails (no silent direct fallback).
- Auto mode tracks persisted last-known-good/cooldown state, per-candidate stability stats, and breaker state.
- Breaker behavior defaults: open after 3 consecutive failures, then half-open retry after cooldown.
- Cooldown is adaptive per candidate (failure streak increases delay up to `cooldown_max_ms`) and resets on successful execution.
- Cooldown handling is reason-class-aware (auth/service denial back off faster than transient network failures) with bounded jitter (`cooldown_jitter_pct`) to reduce herd retries.
- Half-open probation requires consecutive successes (`breaker_half_open_required_successes`) before closing breaker again.
- History retention and size are policy-driven (`history_retention_ms`, `history_max_entries`).
- Policy presets tune breaker/cooldown/probe defaults:
  - `balanced`: current defaults.
  - `aggressive`: faster failover and shorter cooldown.
  - `conservative`: slower failover and longer stabilization tabs.
- Candidate ordering in auto mode is stability-first (latency used as tie-break), with explicit skip reasons (`cooldown` / `breaker_open`) visible in status/explain and dry-run output.
- Text output may truncate long candidate names for alignment only; JSON keeps full candidate values.

### Gateway Output Examples

Text table columns are aligned and consistent across `cluster gateway status`,
`cluster gateway explain`, and routed command `--dry-run`:

```text
candidate                 preferred stability  breaker    cooldown_ms  ok    reason         latency_ms skip           detail
prod-a                    true      5000       closed     -            true  ok             42         -              gateway command bridge reachable
prod-b                    false     200000     open       29000        false connect        15         breaker_open   connection refused
```

JSON example for `cluster gateway explain --format json`:

```json
{
  "cluster": "prod",
  "command": "cluster-gateway-explain",
  "mode": "auto",
  "no_failover": false,
  "selected_candidate": "prod-a",
  "result": "success",
  "would_mutate": {
    "enabled": false,
    "last_good": false,
    "cooldown": false,
    "breaker": false,
    "persistence_write": false
  },
  "probes": [
    {
      "candidate": "prod-a",
      "preferred": true,
      "stability_score": 5000,
      "breaker_state": "closed",
      "cooldown_ms": null,
      "skip_reason": null,
      "historical_latency_ms": 42,
      "ok": true,
      "reason": "ok",
      "latency_ms": 42,
      "detail": "gateway command bridge reachable"
    }
  ],
  "failures": []
}
```

JSON example for routed command dry-run (`cluster status prod --dry-run --format
json`):

```json
{
  "cluster": "prod",
  "command": "cluster-status",
  "mode": "auto",
  "result": "failure",
  "selected_candidate": null,
  "would_mutate": {
    "enabled": false,
    "last_good": false,
    "cooldown": false,
    "breaker": false,
    "persistence_write": false
  },
  "probes": [],
  "failures": []
}
```

Example:

```toml
[plugins.settings."bmux.cluster"]
# Stable endpoint advertised for authenticated consensus RPC: the saved-host
# alias every other member paired with this node under. Local targets are
# forbidden. Aliases are part of cluster provisioning: the same alias must name
# the same paired host on every node.
consensus_endpoint = "prod-a"

[plugins.settings."bmux.cluster".clusters.prod]
targets = ["prod-a", "prod-b", "prod-c"]
gateway_mode = "auto"
# optional; defaults to targets when omitted
# gateway_candidates = ["prod-a", "prod-b"]
```

## Commands

- `cluster init --endpoint <advertised-target>`
- `cluster enrollment-token create --endpoint <target> [--ttl-ms <milliseconds>] [--role voter|observer-edge] [--worker|--no-worker] [--ingress|--no-ingress]`
- `cluster join <token> [--issuer <target>] [--endpoint <advertised-target>]`
- `cluster leave`
- `cluster members`
- `cluster up`
- `cluster status`
- `cluster doctor`
- `cluster hosts`
- `cluster events`
- `cluster pane new`
- `cluster pane move`
- `cluster pane retry`
- `cluster gateway status`
- `cluster gateway explain`
- `cluster gateway doctor`
- `cluster gateway why`
- `cluster gateway history`
- `cluster gateway history-export`
- `cluster gateway history-clear`
- `cluster gateway reset`

## Services

- **`cluster-query/v1`**
- **`cluster-command/v1`**
- **`cluster-worker-command/v3`** — generated accept-lease/launch/adopt/input/resize/signal/restart/close contracts; every mutation carries typed execution identity, generation, control term, and bounded lease authority.
- **`cluster-worker-state/v2`** — generated execution query/inventory; screens are pushed as frames through `cluster-worker-stream/v1`.
- **`cluster-peer-lease/v1`** — the leader issues an active member's ingress a lease for input and resize.
- **`cluster-peer-auth/v1`**
- **`cluster-connection-events/v1`**

### Typing into a cluster pane

Input and resize need a control lease (ADR-0002, at most five seconds). The leader issues it
after a quorum confirmed that it leads; the ingress has the worker verify and accept it, sends
every key under it, and renews it after 1.5 seconds while someone types, or earlier over links
on which that takes long. So steady typing waits for no consensus read, and goes on through a
loss of quorum shorter than what is left of the lease. Members type in turn because the leases of one term come from one issuer: they rank equal
until something must be fenced off (a new generation, a lifecycle lease, a revoked member, a new
leader), and the next lease then outranks every one before it.

After a lease ran out, a key is refused when the next lease takes more than a second. It is
still being acquired then, and the attach client's retry finds it.

**Upgrade all members together.** Leases issued by the leader came with
`cluster-worker-command/v3`, and v2 is no longer served. While members run versions on both
sides of that change:

- A launch between them waits: the new pane shows as unavailable, with the reason, until its
  worker and the leader both run the same side, and starts then.
- An upgraded member cannot type into or resize any pane while an old member leads, and never a
  pane whose worker is old. An old member cannot type into a pane whose worker is upgraded.
- Panes that run keep running.

A worker keeps the outcomes of input and resize for five minutes, to answer retries once. The
leader prunes control commands a day after they finished; it never prunes a pending workflow.

`scripts/perf-cluster-input.sh` measures the input budgets of ADR-0008 (see `perf/README.md`).

## Service Contract Notes

- `cluster-query/v1`
  - `identity` returns the local public node identity, optional current cluster ID, and explicit wire/peer/schema/plugin/feature compatibility offer.
  - `members` returns durable public membership, signed credential validity/issuer metadata, negotiated compatibility, and member states.
  - `list_clusters` returns settings-resolved cluster inventory.
  - `status` returns host states from probe execution (`ready` or `degraded`).
  - Errors use `list_clusters_failed` / `status_failed`.
- `cluster-command/v1`
  - `init` creates or returns the durable cluster identity; `--endpoint` advertises the stable connections target required by voter consensus startup. Advertised endpoints are saved-host aliases (hosts paired with `bmux connect --pair`) provisioned identically across the cluster. Blank/local/malformed references, duplicate active-member endpoints, and implicit active-voter endpoint rewrites are rejected. Every authenticated connection verifies that the resolved endpoint presents the expected member `NodeId`. The same endpoint may be configured as `plugins.settings."bmux.cluster".consensus_endpoint` for restart-safe activation.
  - `enrollment_token_create`, `redeem_enrollment`, and `join` implement signed, expiring, retry-safe enrollment as generated typed phases; redemption verifies node-key possession and compatibility before consuming the token, then returns an issuer-signed public membership credential.
  - `leave_prepare`, `accept_leave`, and `leave` implement signed, retryable leave coordination without nested service dispatch.
  - `up` returns session id plus per-host launch status payload.
  - `pane_new`, `pane_retry`, and `pane_move` return operation result payloads with pane/session ids.
  - Errors use `up_failed`, `pane_new_failed`, `pane_retry_failed`, and `pane_move_failed`.
- `cluster-peer-auth/v1`
  - `challenge`, `prove`, and `authenticate` provide mutually verified active-member authentication with audience, expiry, credential-serial, signature, and durable single-use nonce checks.
- `cluster-connection-events/v1`
  - `list` returns persisted lifecycle events ring buffer for cluster connections.
  - Errors use `connection_events_list_failed`.
