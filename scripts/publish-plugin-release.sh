#!/usr/bin/env bash
# Publish the official plugin repository: the assets of one GitHub release,
# which bmux knows as github:OWNER/REPO.
#
#   publish-plugin-release.sh BMUX [PACKAGED [RESOURCES]]
#
# BMUX is the published bmux executable the plugins are for. PACKAGED holds one
# directory per target triple, each the install root that
# package-marketplace-plugins.py filled there. Without it (or empty) the index
# stays as it is and is only signed again, which has to happen before it expires.
# RESOURCES holds one directory per package of files without code, such as
# shaders, each with its plugin.toml. Those are for every bmux build, so they can
# also be published with an empty PACKAGED, between releases. Earlier versions of
# them stay on offer.
#
# Needs gh (GH_TOKEN), jq and a git checkout with tags. GITHUB_REPOSITORY names
# the repository and BMUX_PLUGIN_SIGNING_KEY holds the signing key, which only
# bmux reads.
set -euo pipefail

bmux="$1"
packaged="${2:-}"
resources="${3:-}"
repo="$GITHUB_REPOSITORY"
release=plugins
# Plugins stay on offer for this many bmux releases before the current one.
older_builds=4
# Shown first in the marketplace: not part of bmux, but most people want them.
featured=(bmux.snapshot bmux.permissions bmux.clipboard bmux.js)

site="$(mktemp -d)"
# Empty, so that bmux tells what is built into it.
state="$(mktemp -d)"
trap 'rm -rf "$site" "$state"' EXIT

if ! gh release view "$release" --repo "$repo" >/dev/null 2>&1; then
  # Told apart from a failed request, which must not start an empty repository.
  status="$(gh api "repos/$repo/releases/tags/$release" --silent 2>&1 || true)"
  case "$status" in
  *"HTTP 404"*) ;;
  *)
    echo "cannot tell whether the release '$release' exists: $status" >&2
    exit 1
    ;;
  esac
  gh release create "$release" --repo "$repo" --latest=false --title "bmux plugins" \
    --notes "The files of bmux's plugin repository. Install plugins with \`bmux plugin install\`."
fi

assets="$(gh release view "$release" --repo "$repo" --json assets --jq '.assets[].name')"
if grep -qx index.json <<<"$assets"; then
  gh release download "$release" --repo "$repo" --pattern index.json --dir "$site"
fi

files_of_index() {
  jq -r '.payload | fromjson | .plugins + (.resource_releases // []) | .[]
    | (.artifacts[], (.resources // empty)) | .file' "$1" | sort -u
}

arguments=()
if [ -n "$packaged" ]; then
  # Anything the previous index did not name is left over from older releases.
  if [ -f "$site/index.json" ]; then
    named="$(files_of_index "$site/index.json")"
    while read -r asset; do
      if [ -n "$asset" ] && [ "$asset" != index.json ] && ! grep -qxF "$asset" <<<"$named"; then
        gh release delete-asset "$release" "$asset" --repo "$repo" --yes
      fi
    done <<<"$assets"
  fi
  for root in "$packaged"/*/; do
    arguments+=(--source "$(basename "$root")=${root%/}")
  done
  while read -r tag; do
    [ -n "$tag" ] || continue
    commit="$(git rev-list -n1 "$tag")"
    arguments+=(--keep "${tag#v}+$commit")
  done < <(gh release list --repo "$repo" --exclude-drafts --limit 50 --json tagName \
    --jq '.[].tagName | select(startswith("v"))' | head -n "$((older_builds + 1))")
  # Without any, everything published before would go off offer.
  case " ${arguments[*]} " in
  *" --keep "*) ;;
  *) echo "cannot tell which bmux releases there are" >&2; exit 1 ;;
  esac
else
  [ -f "$site/index.json" ] || { echo "there is no index to sign again" >&2; exit 1; }
  arguments+=(--keep all)
fi

if [ -n "$resources" ]; then
  for package in "$resources"/*/; do
    [ -f "$package/plugin.toml" ] || { echo "$package has no plugin.toml" >&2; exit 1; }
    arguments+=(--resources "${package%/}")
  done
fi

# Signing again adds no plugin, so one that only the next release brings is not
# on offer yet.
offered=""
if [ -z "$packaged" ]; then
  offered="$(jq -r '.payload | fromjson | .plugins[].id' "$site/index.json")"
fi
for plugin in "${featured[@]}"; do
  if [ -n "$packaged" ] || grep -qxF "$plugin" <<<"$offered"; then
    arguments+=(--featured "$plugin")
  fi
done

report="$("$bmux" plugin repository publish "$site" \
  --name "bmux plugins" \
  --description "The plugins made with bmux" \
  --publisher "The bmux project" \
  "${arguments[@]}")"
printf '%s\n' "$report"

# Every bmux refuses an index signed by another key than the one built into it,
# so nothing is uploaded that this one would refuse.
trusted="$(BMUX_STATE_DIR="$state" "$bmux" plugin repository list --json | jq -r --arg repo "$repo" \
  '.[] | select(.third_party | not)
    | select(.location | ascii_downcase | contains("github.com/" + ($repo | ascii_downcase) + "/"))
    | .fingerprint')"
if [ -z "$trusted" ] || ! grep -qF "$trusted" <<<"$report"; then
  {
    echo "This bmux does not trust what was just signed, so nothing is uploaded."
    echo "It trusts github:$repo signed by: ${trusted:-nobody}"
    echo "Name the repository and the public key of BMUX_PLUGIN_SIGNING_KEY in"
    echo "plugins/marketplace-plugin/repositories.toml, and release that bmux first."
  } >&2
  exit 1
fi

# The index names the libraries, so it goes last.
libraries=()
for file in "$site"/*; do
  [ "$(basename "$file")" = index.json ] || libraries+=("$file")
done
if [ "${#libraries[@]}" -gt 0 ]; then
  gh release upload "$release" "${libraries[@]}" --repo "$repo" --clobber
fi
gh release upload "$release" "$site/index.json" --repo "$repo" --clobber
