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

# Every component a container paints goes through the picture cache (`PaintCx::paint_retained`,
# `paint_retained_at`, `paint_component`), so a direct `.paint(` call in the library code of the
# TUI layers and of the component hosts built on them (the plugin host's component viewport, the
# plugin UI's element tree, the presenter and its runtime, and plugins) must be listed, with
# why, in scripts/tui-direct-paints.allow: delegation to a component with the same layout node,
# roots painted into a frame of their own, painters that are not components, and children that
# cannot keep a picture of their own. Method calls (`.paint(`) and path calls
# (`Component::paint(`) both count. Test modules (from a `#[cfg(test)] mod name {` at the top
# level to its closing `}` in column one, `tests.rs`, `*_tests.rs`, `tests/`), benches and comment
# lines (doc examples included) are not scanned.
allow="scripts/tui-direct-paints.allow"
found="$(
    grep -rlE --include='*.rs' '(\.|::)paint\(' packages/tui/src packages/tui-components/src \
        packages/tui-runtime/src packages/arrange/src packages/plugin/src packages/plugin-ui/src \
        packages/presenter/src packages/presenter-runtime/src plugins/*/src |
        LC_ALL=C sort | while read -r file; do
        case "${file}" in
            */tests.rs | *_tests.rs | */tests/* | *_bench.rs | */bench.rs) continue ;;
        esac
        awk -v file="${file}" '
            skip && /^\}/ { skip = 0; next }
            skip { next }
            /^#\[cfg\(test\)\]/ { attribute = NR; next }
            attribute == NR - 1 && /^(pub(\([a-z]+\))? )?mod [A-Za-z0-9_]+ \{/ { skip = 1; next }
            /^[ \t]*\/\// { next }
            /(\.|::)paint\(/ { line = $0; sub(/^[ \t]+/, "", line); print file ": " line }
        ' "${file}"
    done | LC_ALL=C sort
)"
listed="$({ grep -vE '^[[:space:]]*(#|$)' "${allow}" || true; } | LC_ALL=C sort)"
unlisted="$(LC_ALL=C comm -23 <(printf '%s\n' "${found}") <(printf '%s\n' "${listed}") | grep -v '^$' || true)"
if [[ -n "${unlisted}" ]]; then
    echo "tui paint-cache violation: direct child paints that bypass the picture cache" >&2
    echo "(paint children with PaintCx::paint_retained/paint_retained_at, or list the call" >&2
    echo "with why it must paint directly in ${allow})" >&2
    printf '%s\n' "${unlisted}" >&2
    status=1
fi
stale="$(LC_ALL=C comm -13 <(printf '%s\n' "${found}") <(printf '%s\n' "${listed}") | grep -v '^$' || true)"
if [[ -n "${stale}" ]]; then
    echo "tui paint-cache violation: ${allow} lists direct paints that no longer exist" >&2
    printf '%s\n' "${stale}" >&2
    status=1
fi

if [[ "${status}" -eq 0 ]]; then
    echo "tui paint-cache guard passed"
fi
exit "${status}"
