#!/usr/bin/env bash
# The browser host (`attach --web`) and its HTTP/TLS stack stay out of minimal CLI builds.
set -euo pipefail
check_graph() {
    local expected=$1 graph
    shift
    graph=$(cargo tree --locked -p bmux_cli -e normal,build --prefix none "$@")
    if grep -Eq '^(bmux_web_host|reqwest|hyper|rustls) v' <<<"$graph"; then
        [[ $expected == present ]] || { echo "Unexpected web host or HTTP stack: $*" >&2; return 1; }
    else
        [[ $expected == absent ]] || { echo "Missing web host: $*" >&2; return 1; }
    fi
}
check_graph absent --no-default-features
check_graph absent --no-default-features --features bundled-plugin-pane-runtime,bundled-plugin-windows,bundled-plugin-sessions,bundled-plugin-contexts,bundled-plugin-clients
check_graph present --no-default-features --features web
check_graph present
