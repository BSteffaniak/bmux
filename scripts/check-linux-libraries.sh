#!/usr/bin/env bash
# Fails if a published Linux file needs the C++ library (libstdc++), which minimal servers and
# containers lack: there a plugin that needs it does not load, and nor do those that require it.
# Files that are not ELF are skipped, but a directory or file without any ELF file is an error.
#
#   scripts/check-linux-libraries.sh FILE_OR_DIRECTORY...
set -euo pipefail
[ $# -gt 0 ] || { echo "usage: $0 FILE_OR_DIRECTORY..." >&2; exit 2; }
bad=0
for root in "$@"; do
  checked=0
  while IFS= read -r -d '' file; do
    [ "$(head -c 4 "$file" | od -An -tx1 | tr -d ' ')" = 7f454c46 ] || continue
    checked=$((checked + 1))
    needed=$(LC_ALL=C readelf -d "$file")
    if grep -E 'NEEDED.*\[libstdc\+\+' <<<"$needed" >&2; then
      echo "$file needs libstdc++; link it statically (CXXSTDLIB in release.yml)" >&2
      bad=1
    fi
  done < <(find "$root" -type f -print0)
  [ "$checked" -gt 0 ] || { echo "$root has no ELF files to check" >&2; exit 1; }
  echo "$root: $checked files checked"
done
exit "$bad"
