#!/usr/bin/env bash
# Describes a release that waits for approval, as Markdown: what is in it, what
# changed since the last one, and how the tests of its commit went.
#
#   describe-release.sh FILES
#
# Needs gh (GH_TOKEN), a checkout with tags, and VERSION, GITHUB_SHA,
# GITHUB_REPOSITORY and GITHUB_SERVER_URL.
set -euo pipefail

files="$1"
url="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY"

echo "## bmux $VERSION"
echo
echo "Built from [\`${GITHUB_SHA:0:9}\`]($url/commit/$GITHUB_SHA). Approving publishes these files; nothing is built again."
echo

tests="$(gh run list --repo "$GITHUB_REPOSITORY" --workflow ci.yml --commit "$GITHUB_SHA" --limit 1 \
  --json status,conclusion,url --jq '.[] | "[\(if .status == "completed" then .conclusion else .status end)](\(.url))"')"
echo "**Tests of this commit** (Build and Test): ${tests:-not run}"
echo

echo "| File | Size |"
echo "| --- | ---: |"
for file in "$files"/*; do
  # shellcheck disable=SC2016 # Markdown's backticks
  printf '| `%s` | %s |\n' "$(basename "$file")" "$(du -h "$file" | cut -f1)"
done
echo

last="$(gh release list --repo "$GITHUB_REPOSITORY" --exclude-drafts --limit 50 --json tagName \
  --jq '[.[].tagName | select(startswith("v"))][0] // empty')"
if [ -n "$last" ]; then
  echo "### Since $last"
  echo
  echo "$(git rev-list --count "$last..$GITHUB_SHA") commits ([compare]($url/compare/$last...$GITHUB_SHA)). The newest:"
  echo
  git log --max-count=50 --format="- [\`%h\`]($url/commit/%H) %s" "$last..$GITHUB_SHA"
fi
