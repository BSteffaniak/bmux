#!/usr/bin/env bash
# The framework's picture cache (bmux_tui::picture::cache) is the only retained paint output the
# TUI layers may keep: no rendered-row, wrapped-row or line caches, and nothing outside bmux_tui
# lends, reads or maintains picture cache entries (drivers configure it and read its counters).
# See INVARIANTS.md ("Retained pictures are complete, local and disposable") and
# docs/development/plane-foundation-plan.md.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${root}"

status=0

rows="$(grep -rniE --include='*.rs' '(rendered|wrapped|painted|text|line)_?rows?_?cache|\brow_?cache' \
    packages/tui packages/tui-components packages/tui-runtime || true)"
if [[ -n "${rows}" ]]; then
    echo "tui paint-cache violation: row or line caches of rendered output in the TUI layers" >&2
    printf '%s\n' "${rows}" >&2
    status=1
fi

entries="$(grep -rnE --include='*.rs' 'lend_picture_cache|take_picture_cache|\bPictureCache\b' \
    packages plugins | grep -v '^packages/tui/src/' || true)"
if [[ -n "${entries}" ]]; then
    echo "tui paint-cache violation: picture cache entries are framework-owned (bmux_tui only)" >&2
    printf '%s\n' "${entries}" >&2
    status=1
fi

if [[ "${status}" -eq 0 ]]; then
    echo "tui paint-cache guard passed"
fi
exit "${status}"
