const CHANNELS = ["stable", "nightly"];
const CHANNEL_SET = new Set(CHANNELS);
// `<channel>/bmux/` holds what `clippier dist` publishes for the product:
// `latest.json`, the install scripts and a mirror of each release's assets.
// Other projects share the bucket under `<project>/<channel>/...`, with the
// same layout (`apt`, `rpm` and one directory per product).
const STATIC_PATH =
  /^\/(?:[a-z0-9][a-z0-9-]*\/)?(stable|nightly)\/[a-z0-9][a-z0-9._-]*\/[^?#]+$/;

function pickChannel(url) {
  const channel = url.searchParams.get("channel") || "stable";
  return CHANNEL_SET.has(channel) ? channel : "stable";
}

function fallbackVersion(channel, env) {
  return channel === "nightly" ? env.NIGHTLY_VERSION : env.STABLE_VERSION;
}

function staticContentType(pathname) {
  if (pathname.endsWith(".json")) return "application/json; charset=utf-8";
  if (pathname.endsWith(".txt")) return "text/plain; charset=utf-8";
  if (pathname.endsWith(".deb")) return "application/vnd.debian.binary-package";
  if (pathname.endsWith(".rpm")) return "application/x-rpm";
  if (pathname.endsWith(".gz")) return "application/gzip";
  if (pathname.endsWith(".zip")) return "application/zip";
  if (pathname.endsWith(".gpg") || pathname.endsWith(".asc")) {
    return "application/pgp-signature";
  }
  return "application/octet-stream";
}

async function fetchJsonObject(env, key) {
  const object = await env.PACKAGES_BUCKET.get(key);
  if (!object) {
    return null;
  }

  try {
    return await object.json();
  } catch {
    return null;
  }
}

async function resolveChannelMetadata(host, channel, env) {
  const released = await fetchJsonObject(env, `${channel}/bmux/latest.json`);
  if (released?.version) {
    return {
      channel,
      version: released.version,
      artifacts_base: `https://${host}/${channel}/bmux/${released.version}`,
      apt_base: `https://${host}/${channel}/apt`,
      rpm_base: `https://${host}/${channel}/rpm`,
      updated_at: null,
    };
  }

  const manifest = await fetchJsonObject(env, `${channel}/latest.json`);
  if (manifest?.version) {
    return {
      channel,
      version: manifest.version,
      artifacts_base:
        manifest.artifacts_base ??
        `https://${host}/${channel}/artifacts/${manifest.version}`,
      apt_base: manifest.apt_base ?? `https://${host}/${channel}/apt`,
      rpm_base: manifest.rpm_base ?? `https://${host}/${channel}/rpm`,
      updated_at: manifest.updated_at ?? null,
    };
  }

  const version = fallbackVersion(channel, env);
  return {
    channel,
    version,
    artifacts_base: `https://${host}/${channel}/artifacts/${version}`,
    apt_base: `https://${host}/${channel}/apt`,
    rpm_base: `https://${host}/${channel}/rpm`,
    updated_at: null,
  };
}

function installScript(host, channel, version) {
  if (!/^[A-Za-z0-9.-]+$/.test(host) || !CHANNEL_SET.has(channel) ||
      !/^[A-Za-z0-9][A-Za-z0-9_.+-]*$/.test(version)) {
    throw new Error("Unsafe install metadata");
  }
  return `#!/usr/bin/env sh
set -eu

CHANNEL="${channel}"
VERSION="${version}"
HOST="${host}"

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"

case "$ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
esac

TARGET=""
case "$OS" in
  darwin)
    if [ "$ARCH" = "x86_64" ]; then TARGET="x86_64-apple-darwin"; fi
    if [ "$ARCH" = "aarch64" ]; then TARGET="aarch64-apple-darwin"; fi
    ;;
  linux)
    if [ "$ARCH" = "x86_64" ]; then TARGET="x86_64-unknown-linux-gnu"; fi
    if [ "$ARCH" = "aarch64" ]; then TARGET="aarch64-unknown-linux-gnu"; fi
    ;;
esac

if [ -z "$TARGET" ]; then
  echo "Unsupported platform: $OS/$ARCH"
  exit 1
fi

FILE="bmux-$VERSION-$TARGET.tar.gz"
URL="https://$HOST/$CHANNEL/artifacts/$VERSION/$FILE"

umask 077
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT
trap 'exit 1' HUP INT TERM

fail() { echo "$*" >&2; exit 1; }
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    fail 'A SHA-256 utility (sha256sum or shasum) is required'
  fi
}

echo "Downloading $URL"
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --max-filesize 1073741824 "$URL" -o "$TMPDIR/bmux.tar.gz"
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --max-filesize 1048576 "https://$HOST/$CHANNEL/artifacts/$VERSION/SHA256SUMS" -o "$TMPDIR/SHA256SUMS"
EXPECTED="$(awk -v file="$FILE" '
  NF == 2 { name = $2; sub(/^\\*/, "", name); if (name == file) { count++; hash = $1 } }
  END { if (count != 1 || length(hash) != 64 || hash ~ /[^0-9a-f]/) exit 1; print hash }
' "$TMPDIR/SHA256SUMS")" || fail 'Missing or ambiguous archive checksum'
ACTUAL="$(sha256 "$TMPDIR/bmux.tar.gz")"
[ "$ACTUAL" = "$EXPECTED" ] || fail 'Archive checksum mismatch'

# Only inspect the authenticated archive. Reject all non-flat names and duplicate
# members before extraction; no links, special files, or nested paths are allowed.
tar -tzf "$TMPDIR/bmux.tar.gz" > "$TMPDIR/members"
awk '
  $0 == "." || $0 == "./" { if (root++) exit 1; next }
  { name = $0; sub(/^\\.\\//, "", name)
    if (name !~ /^[A-Za-z0-9][A-Za-z0-9_.-]*$/ || seen[name]++ || ++count > 128) exit 1 }
  END { if (!seen["artifacts.json"] || !seen["bmux"] || !seen["bmux-install"]) exit 1 }
' "$TMPDIR/members" || fail 'Unsafe, duplicate, or legacy archive member'
# GNU and BSD tar verbose listings differ in owner columns. Both identify type
# in column one; size is column three (GNU) or five (BSD, numeric link count).
LC_ALL=C tar -tvzf "$TMPDIR/bmux.tar.gz" > "$TMPDIR/types"
awk '
  substr($1, 1, 1) == "d" { if ($NF != "." && $NF != "./") exit 1; next }
  { if (substr($1, 1, 1) != "-") exit 1
    size = ($2 ~ /^[0-9]+$/) ? $5 : $3
    if (size !~ /^[0-9]+$/ || size > 1073741824 || (total += size) > 2147483648) exit 1 }
' "$TMPDIR/types" || fail 'Unsafe archive type or size'
mkdir "$TMPDIR/verified"
tar -xzf "$TMPDIR/bmux.tar.gz" -C "$TMPDIR/verified"
PREFIX="\${BMUX_INSTALL_PREFIX:-/usr/local}"
# This release-target executable is built from the repository-owned Rust xtask,
# authenticated by the archive checksum; it validates the complete inventory.
chmod 700 "$TMPDIR/verified/bmux-install"
"$TMPDIR/verified/bmux-install" install "$TMPDIR/verified" --prefix "$PREFIX" --version "$VERSION-$TARGET"
echo "Installed verified BMUX version at $PREFIX/lib/bmux/versions/$VERSION-$TARGET"
echo "Activated $PREFIX/bin/bmux; prior versions remain intact"
`;
}

function powershellInstallScript(host, channel, version) {
  if (!/^[A-Za-z0-9.-]+$/.test(host) || !CHANNEL_SET.has(channel) ||
      !/^[A-Za-z0-9][A-Za-z0-9_.+-]*$/.test(version)) {
    throw new Error("Unsafe install metadata");
  }
  // String.raw keeps the script's Windows path separators verbatim.
  return String.raw`# BMUX installer for Windows: irm https://${host}/install.ps1 | iex
$ErrorActionPreference = 'Stop'
$Channel = '${channel}'
$Version = '${version}'
$HostName = '${host}'

$Arch = $env:PROCESSOR_ARCHITECTURE
if ($env:PROCESSOR_ARCHITEW6432) { $Arch = $env:PROCESSOR_ARCHITEW6432 }
if ($Arch -ne 'AMD64') { throw "Unsupported Windows architecture: $Arch (BMUX publishes x86_64 Windows builds)" }
$Target = 'x86_64-pc-windows-msvc'
$File = "bmux-$Version-$Target.zip"
$Base = "https://$HostName/$Channel/artifacts/$Version"
if ($env:BMUX_INSTALL_PREFIX) { $Prefix = $env:BMUX_INSTALL_PREFIX } else { $Prefix = Join-Path $env:LOCALAPPDATA 'Programs\bmux' }

$Temp = Join-Path ([IO.Path]::GetTempPath()) ('bmux-install-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Temp | Out-Null
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
  $Archive = Join-Path $Temp 'bmux.zip'
  $Sums = Join-Path $Temp 'SHA256SUMS'
  Write-Host "Downloading $Base/$File"
  Invoke-WebRequest -UseBasicParsing -Uri "$Base/$File" -OutFile $Archive
  Invoke-WebRequest -UseBasicParsing -Uri "$Base/SHA256SUMS" -OutFile $Sums

  # Exactly one well-formed checksum for this archive, checked before it is opened.
  $Expected = @(Get-Content -LiteralPath $Sums | ForEach-Object {
    $Fields = $_ -split '\s+', 2
    if ($Fields.Count -eq 2 -and $Fields[1].TrimStart('*') -ceq $File) { $Fields[0] }
  })
  if ($Expected.Count -ne 1 -or $Expected[0] -cnotmatch '^[0-9a-f]{64}$') { throw 'Missing or ambiguous archive checksum' }
  $Actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash.ToLowerInvariant()
  if ($Actual -ne $Expected[0]) { throw 'Archive checksum mismatch' }

  # Only flat, unique, bounded members; extract after the whole listing passes.
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  $Verified = Join-Path $Temp 'verified'
  New-Item -ItemType Directory -Path $Verified | Out-Null
  $Zip = [IO.Compression.ZipFile]::OpenRead($Archive)
  try {
    $Seen = @{}
    $Total = 0
    foreach ($Entry in $Zip.Entries) {
      $Name = $Entry.FullName
      if ($Name -cnotmatch '^[A-Za-z0-9][A-Za-z0-9_.-]*$' -or $Seen.ContainsKey($Name.ToLowerInvariant()) -or $Seen.Count -ge 128) {
        throw 'Unsafe, duplicate, or nested archive member'
      }
      $Total += $Entry.Length
      if ($Entry.Length -gt 1GB -or $Total -gt 2GB) { throw 'Unsafe archive size' }
      $Seen[$Name.ToLowerInvariant()] = $true
    }
    foreach ($Required in 'artifacts.json', 'bmux.exe', 'bmux-install.exe') {
      if (-not $Seen.ContainsKey($Required)) { throw "Archive lacks $Required" }
    }
    foreach ($Entry in $Zip.Entries) {
      [IO.Compression.ZipFileExtensions]::ExtractToFile($Entry, (Join-Path $Verified $Entry.FullName))
    }
  } finally {
    $Zip.Dispose()
  }

  # The repository-owned Rust installer, authenticated by the archive checksum,
  # validates the complete inventory and activates the version.
  & (Join-Path $Verified 'bmux-install.exe') install $Verified --prefix $Prefix --version "$Version-$Target"
  if ($LASTEXITCODE -ne 0) { throw "bmux-install failed with exit code $LASTEXITCODE" }

  $Bin = Join-Path $Prefix 'bin'
  $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  if (-not (@($UserPath -split ';') -contains $Bin)) {
    $NewPath = (@($UserPath, $Bin) | Where-Object { $_ }) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $NewPath, 'User')
    Write-Host "Added $Bin to your user PATH; open a new terminal to use bmux."
  }
  Write-Host "Installed verified BMUX version at $Prefix\lib\bmux\versions\$Version-$Target"
  Write-Host "Activated $Bin\bmux.exe; prior versions remain intact"
} finally {
  Remove-Item -LiteralPath $Temp -Recurse -Force -ErrorAction SilentlyContinue
}
`;
}

// The install script `clippier dist` rendered for the channel's latest
// release, or null before the first such release.
async function releasedInstaller(env, channel, file) {
  const object = await env.PACKAGES_BUCKET.get(`${channel}/bmux/${file}`);
  return object ? await object.text() : null;
}

async function serveStatic(pathname, env) {
  const key = pathname.replace(/^\//, "");
  const object = await env.PACKAGES_BUCKET.get(key);
  if (!object) {
    return new Response("Not found", { status: 404 });
  }

  const headers = new Headers();
  headers.set("content-type", staticContentType(pathname));
  headers.set("cache-control", "public, max-age=300");
  const etag = object.httpEtag;
  if (etag) {
    headers.set("etag", etag);
  }

  return new Response(object.body, { headers });
}

export { installScript, powershellInstallScript, resolveChannelMetadata };

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const host = env.PACKAGES_HOST || url.host;

    if (STATIC_PATH.test(url.pathname)) {
      return serveStatic(url.pathname, env);
    }

    if (url.pathname === "/channels.json") {
      const stable = await resolveChannelMetadata(host, "stable", env);
      const nightly = await resolveChannelMetadata(host, "nightly", env);
      return Response.json(
        { stable, nightly },
        {
          headers: {
            "cache-control": "no-store",
          },
        },
      );
    }

    if (url.pathname === "/install") {
      const channel = pickChannel(url);
      const script = (await releasedInstaller(env, channel, "install.sh")) ??
        installScript(host, channel, (await resolveChannelMetadata(host, channel, env)).version);
      return new Response(script, {
        headers: {
          "content-type": "text/x-shellscript; charset=utf-8",
          "cache-control": "no-store",
        },
      });
    }

    if (url.pathname === "/install.ps1") {
      const channel = pickChannel(url);
      const script = (await releasedInstaller(env, channel, "install.ps1")) ??
        powershellInstallScript(host, channel, (await resolveChannelMetadata(host, channel, env)).version);
      return new Response(script, {
        headers: {
          "content-type": "text/plain; charset=utf-8",
          "cache-control": "no-store",
        },
      });
    }

    if (url.pathname === "/" || url.pathname === "") {
      const channel = pickChannel(url);
      return new Response(
        `bmux package endpoint\n\n- channel: ${channel}\n- install: https://${host}/install?channel=${channel}\n- install (Windows PowerShell): irm https://${host}/install.ps1?channel=${channel} | iex\n- metadata: https://${host}/channels.json\n`,
        { headers: { "content-type": "text/plain; charset=utf-8" } },
      );
    }

    return new Response("Not found", { status: 404 });
  },
};
