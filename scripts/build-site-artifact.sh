#!/usr/bin/env bash
# Build the complete Pages site without native plugins or backend deployment.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
: "${BMUX_NIX_TOOLCHAIN:?Use nix develop --command bash scripts/build-site-artifact.sh OUTPUT}"
OUTPUT="${1:?New output directory required}"
[[ ! -e "$OUTPUT" ]] || { echo 'Output already exists' >&2; exit 2; }
mkdir -p "$OUTPUT"
OUTPUT="$(cd "$OUTPUT" && pwd)"
# Stage the content-addressed viewer bundle BEFORE docs compilation.
BMUX_WEB_ASSET_OUTPUT="$OUTPUT/viewer" bash scripts/build-web-renderer.sh
cargo run --locked --release -p bmux_docs_site -- gen --output "$OUTPUT/site"
# HyperChad's static generator currently hardcodes its upstream demo metadata,
# ignoring AppBuilder's title/description (the dynamic renderer honors them).
# Normalize that known generator fallback at the static artifact boundary only.
python3 - "$OUTPUT/site" <<'PY'
from pathlib import Path
import sys
for page in Path(sys.argv[1]).rglob('*.html'):
    text = page.read_text()
    text = text.replace('<title>MoosicBox</title>', '<title>bmux — Live broadcasts and documentation</title>')
    text = text.replace('content="MoosicBox: A music app for cows"',
                        'content="bmux terminal multiplexer documentation and live broadcasts"')
    page.write_text(text)
PY
# Files served at the site root as they are: the phone pairing page (/p) and the
# Android App Links statement (/.well-known/assetlinks.json). The page's CSP
# allows only its own inline script and style, by hash, filled in here.
cp -R packages/docs-site/static-root/. "$OUTPUT/site/"
python3 -I - "$OUTPUT/site/p.html" <<'PY'
import base64, hashlib, re, sys
from pathlib import Path
page = Path(sys.argv[1])
text = page.read_text()
digest = lambda body: base64.b64encode(hashlib.sha256(body.encode()).digest()).decode()
script = re.search(r'<script>(.*?)</script>', text, re.S).group(1)
style = re.search(r'<style>(.*?)</style>', text, re.S).group(1)
assert 'SCRIPT_HASH' in text and 'STYLE_HASH' in text
page.write_text(text.replace('SCRIPT_HASH', digest(script)).replace('STYLE_HASH', digest(style)))
PY
# Exact content-addressed URLs get immutable caching; HTML keeps Pages defaults.
node scripts/site-cache-headers.mjs "$OUTPUT/site"
mkdir "$OUTPUT/tools"
cp infra/live-terraform/tools/package*.json "$OUTPUT/tools/"
(cd "$OUTPUT/tools" && npm ci --ignore-scripts --no-audit --no-fund)
git rev-parse HEAD > "$OUTPUT/REVISION"
# shellcheck disable=SC2094
(cd "$OUTPUT" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS)
echo "Immutable site candidate: $OUTPUT"
