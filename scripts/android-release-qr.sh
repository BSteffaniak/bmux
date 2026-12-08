#!/usr/bin/env bash
# Adds "Install on Android" to a published GitHub release: a QR code that downloads the
# release's signed APK on a phone, attached to the release as a PNG and shown at the top
# of its notes, with the direct link and the APK's SHA-256.
#
#   scripts/android-release-qr.sh TAG
#
# Needs `gh` (authenticated, e.g. GH_TOKEN in CI) and `qrencode`. The repository is
# GITHUB_REPOSITORY (set in Actions) or the current checkout's. Re-running replaces the
# section and the PNG instead of adding another.
set -euo pipefail

die() {
  echo "android-release-qr: $*" >&2
  exit 1
}

[[ $# -eq 1 ]] || die "usage: $0 TAG"
tag="$1"
command -v gh >/dev/null || die "gh is not installed"
command -v qrencode >/dev/null || die "qrencode is not installed"
repo="${GITHUB_REPOSITORY:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}"

begin='<!-- android-install -->'
end='<!-- /android-install -->'

assets="$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[] | "\(.name)\t\(.url)\t\(.size)"')"
apk_line="$(grep -E $'^[^\t]+-android-[^\t]+\\.apk\t' <<<"$assets" | head -1 || true)"
[[ -n "$apk_line" ]] || die "release $tag has no *-android-*.apk asset"
IFS=$'\t' read -r apk_name apk_url apk_size <<<"$apk_line"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# The QR encodes the permanent download URL of the APK itself: scanning it on the phone
# downloads the APK straight away.
qr_name="${apk_name%.apk}-qr.png"
qrencode -t PNG -s 8 -m 2 -l M -o "$work/$qr_name" "$apk_url"
gh release upload "$tag" "$work/$qr_name" --repo "$repo" --clobber
qr_url="https://github.com/$repo/releases/download/$tag/$qr_name"

sha=""
if grep -qE $'^SHA256SUMS\t' <<<"$assets"; then
  gh release download "$tag" --repo "$repo" --pattern SHA256SUMS --dir "$work"
  sha="$(awk -v name="$apk_name" '$2 == name || $2 == "*" name { print $1 }' "$work/SHA256SUMS")"
fi

size_mb=$(( (apk_size + 500000) / 1000000 ))
{
  echo "$begin"
  echo "## Install on Android"
  echo
  echo "<a href=\"$apk_url\"><img src=\"$qr_url\" width=\"220\" alt=\"QR code: download $apk_name\"></a>"
  echo
  echo "Scan with the phone's camera to download **[$apk_name]($apk_url)** ($size_mb MB), open it,"
  echo "and allow installs from your browser when Android asks. Every release is signed with"
  echo "the same key, so it installs over the previous one."
  if [[ -n "$sha" ]]; then
    echo
    echo "SHA-256: \`$sha\`"
  fi
  echo "$end"
} >"$work/section.md"

# Replace an earlier section (between the markers) or put the new one first.
gh release view "$tag" --repo "$repo" --json body --jq .body >"$work/body.md"
awk -v begin="$begin" -v end="$end" '
  $0 == begin { skip = 1; next }
  $0 == end { skip = 0; next }
  !skip
' "$work/body.md" | sed '/./,$!d' >"$work/rest.md"
{
  cat "$work/section.md"
  if [[ -s "$work/rest.md" ]]; then
    echo
    cat "$work/rest.md"
  fi
} >"$work/notes.md"
gh release edit "$tag" --repo "$repo" --notes-file "$work/notes.md" >/dev/null
echo "release $tag: install QR for $apk_name -> $qr_url"
