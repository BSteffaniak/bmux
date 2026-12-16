#!/usr/bin/env bash
# Which of bmux's own relays a master push changes: the share relay
# (bmux.io, infra/share-relay) and the iroh relay (use1.relay.bmux.io,
# infra/iroh-relay). Clippier owns Cargo analysis (Cargo.lock included); this
# handles the relays' non-Cargo inputs and picks the share relay out of
# Clippier's affected-packages JSON. A deploy restarts the relay, which drops
# the shares it holds, so only a change to what it runs deploys it.
set -euo pipefail
case "${1:?inputs or result required}" in
  inputs)
    share=false
    iroh=false
    analyze=false
    if [[ "${GITHUB_EVENT_NAME:?}" == workflow_dispatch ]]; then
      case "${RELAY:?}" in
        share) share=true ;;
        iroh) iroh=true ;;
        both) share=true; iroh=true ;;
        *) echo "unknown relay: $RELAY" >&2; exit 2 ;;
      esac
    elif ! git cat-file -e "${BASE:-}^{commit}" 2>/dev/null ||
         ! git cat-file -e "${HEAD:-}^{commit}" 2>/dev/null; then
      # Missing push history must not silently skip a deploy.
      share=true
      iroh=true
    else
      changed="$(mktemp)"
      trap 'rm -f "$changed"' EXIT
      git diff --no-renames --name-only -z "$BASE" "$HEAD" > "$changed"
      while IFS= read -r -d '' path; do
        case "$path" in
          .github/workflows/relay-deploy.yml|scripts/relay-deploy-changes.sh)
            share=true; iroh=true ;;
          infra/share-relay/*|packages/share-relay/Dockerfile*) share=true ;;
          infra/iroh-relay/*) iroh=true ;;
          Cargo.toml|Cargo.lock|*/Cargo.toml|.cargo/*|packages/*|plugins/*) analyze=true ;;
        esac
      done < "$changed"
    fi
    printf 'share=%s\niroh=%s\nanalyze=%s\n' "$share" "$iroh" "$analyze" >> "$GITHUB_OUTPUT"
    ;;
  result)
    share="${SHARE:?}"
    if [[ "$share" != true && "${ANALYZE:?}" == true ]]; then
      # Missing or malformed analysis fails the job, never silently skips.
      jq -e '.affected_packages | type == "array"' <<< "$CLIPPIER_RESULT" > /dev/null
      share="$(jq -r 'any(.affected_packages[]; .name == "bmux_share_relay")' <<< "$CLIPPIER_RESULT")"
    fi
    printf 'share=%s\n' "$share" >> "$GITHUB_OUTPUT"
    echo "Share relay changed: $share; iroh relay changed: ${IROH:?}"
    ;;
  *) exit 2 ;;
esac
