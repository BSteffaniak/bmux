# Distribution

bmux distribution is channel-based and hosted on Cloudflare at:

- `https://packages.bmux.dev/stable`
- `https://packages.bmux.dev/nightly`

## Worker endpoints

- `GET /install` (defaults to stable)
- `GET /install?channel=nightly`
- `GET /install.ps1` and `GET /install.ps1?channel=nightly` (Windows PowerShell)
- `GET /channels.json`
- `GET /stable/*` and `GET /nightly/*` package/repository content proxied from R2

## APT

APT repositories are exposed at:

- `https://packages.bmux.dev/stable/apt`
- `https://packages.bmux.dev/nightly/apt`

Example source entry:

```text
deb [arch=amd64] https://packages.bmux.dev/stable/apt stable main
```

## RPM

RPM repositories are exposed at:

- `https://packages.bmux.dev/stable/rpm`
- `https://packages.bmux.dev/nightly/rpm`

Example repo file:

```ini
[bmux-stable]
name=bmux stable
baseurl=https://packages.bmux.dev/stable/rpm
enabled=1
gpgcheck=1
```

## npm packages

- Main packages: `bmux` and its alias `@bmux/cli`
- Platform packages: `@bmux/<platform>`, each holding `bmux` and
  `bmux-gpu-probe`

The main package's launcher runs the executable of the installed platform
package and nothing else; it never falls back to a `bmux` on `PATH`.
`BMUX_BINARY_PATH` names another executable to run instead.

## Releases

Releases are built by `clippier dist`, configured by the `[dist]` section of
`clippier.toml` and run by the reusable MoosicBox workflow
`clippier-dist.yml`, which `.github/workflows/release-build.yml` calls.
Each target is built once; the archives, deb/rpm packages and npm packages
are all made from those binaries:

- `bmux-VERSION-TARGET.tar.gz` (`.zip` on Windows): `bmux`, `bmux-gpu-probe`
  (which `bmux render backends` runs), `LICENSE` and an `artifacts.json` inventory of their sizes and SHA-256 digests,
  listed in `SHA256SUMS`, with GitHub build provenance attestations
- `bmux_VERSION_ARCH.deb` and `bmux-VERSION-1.ARCH.rpm`, installing
  `/usr/bin/bmux`, `/usr/bin/bmux-gpu-probe` and the inventory at `/usr/share/bmux/artifacts.json`,
  added to the signed apt and rpm repositories of the channel
- the npm packages above
- `install.sh` and `install.ps1`, and the channel's `latest.json`, at
  `https://packages.bmux.dev/CHANNEL/bmux/`

The web renderer assets and the Android app are in the same GitHub release and
`SHA256SUMS`.

**Every push to master builds a release.** `release.yml` builds all of it
(the everyday bmux for every system, the plugins outside it, the web assets
and the Android app; `release-build.yml`), puts the files together, and
waits. Nothing is published until someone approves the run (environment
`production-approval`), and then the files that are already there are
published; nothing is built again. The run's summary lists the files, the
commits since the last release and how the commit's tests went.

- Pushes that change only documentation, fuzzing, infrastructure or
  simulations build nothing.
- One build runs at a time. Of the pushes that come meanwhile, the newest is
  next.
- A finished build retires the older ones that still wait for approval.
- Rejecting a build, or leaving it, releases nothing. GitHub drops a run
  that waited 30 days.

**Versions:** while `Cargo.toml` names a numbered prerelease such as
`0.0.1-alpha.5`, each build is one of its own, numbered by its run
(`0.0.1-alpha.445`), and `scripts/stamp-version.py` gives the checkout that
version before it is built. Another version, such as `0.1.0`, is released as
it is, once; builds stop at the start until `Cargo.toml` names the next. To
release an exact version without that, start the workflow by hand with
`version`. The bcode crates bmux links ask for bmux crates of a version too,
so a new base version has to be allowed there first.

**Channels:** releases go only to GitHub. npm, and the apt, rpm and install
script repositories, need their secrets (`NPM_TOKEN` or npm trusted
publishing; `GPG_PRIVATE_KEY`, `GPG_KEY_ID`, `GPG_PASSPHRASE` if the key has
one, and the four `CLOUDFLARE_R2_*` ones) and a job after `approve` in
`release.yml` that publishes the run's `release` artifact with
`clippier dist publish` or `clippier dist repo`.

**The tag** is created when a build is approved. GitHub lets no workflow's
own token tag a commit once master's workflow files differ from that
commit's, so this needs a deploy key that may write, kept as a secret that
only the approved job can read:

```sh
ssh-keygen -t ed25519 -N "" -C "bmux release tags" -f bmux-release-tag
gh repo deploy-key add bmux-release-tag.pub --allow-write --title "bmux release tags"
gh secret set BMUX_RELEASE_TAG_KEY --env production-approval < bmux-release-tag
rm bmux-release-tag bmux-release-tag.pub
```

Without the key, a release whose workflow files are outdated stops at its
tag. Push the tag by hand, then run the failed jobs again; nothing is
rebuilt:

```sh
git push origin COMMIT:refs/tags/vVERSION
gh run rerun RUN --failed
```

**Curl installation:** `curl -fsSL https://packages.bmux.dev/install |
sh`
(`?channel=nightly` for nightly builds). `/install` serves the script the
channel's latest release published; it needs curl (or wget), tar and a
SHA-256 tool. It downloads the archive for the detected target from the
GitHub release, verifies its single `SHA256SUMS` entry **before** opening
it, refuses anything but flat regular members, installs into the immutable
`PREFIX/lib/bmux/versions/VERSION-TARGET` directory (default prefix
`~/.local`, `--prefix` or `BMUX_INSTALL_PREFIX` override) and atomically
points `PREFIX/bin/bmux` at it. Installed versions are never replaced.

**Windows installation:** `irm https://packages.bmux.dev/install.ps1 | iex`
does the same with the `.zip`, into `%LOCALAPPDATA%\Programs\bmux`, copying
`bmux.exe` into its `bin` (a running copy is moved aside first) and adding
that to the user `PATH`.

Until a release has published its scripts, the Worker serves its built-in
installers for the previous release layout.

**Signed checksums (optional).** Once the `BMUX_MINISIGN_SECRET_KEY`
repository secret holds a minisign secret key, `release.yml` signs each
release's `SHA256SUMS` and attaches `SHA256SUMS.minisig` to the GitHub
release. Without the secret, releases are unchanged. To set it up:

```sh
minisign -G -p bmux-release.pub -s bmux-release.key  # or -W for no password
gh secret set BMUX_MINISIGN_SECRET_KEY < bmux-release.key
gh secret set BMUX_MINISIGN_PASSWORD   # skip for a -W key
```

Publish `bmux-release.pub` (for example in this document) and keep the
secret key offline. Anyone can then check a release by hand:

```sh
minisign -Vm SHA256SUMS -p bmux-release.pub
```

The installers do not check the signature yet: they are rendered by
`clippier dist`, which would verify `SHA256SUMS.minisig` against an embedded
public key once one is published.

### Plugin repository

Plugins that published builds do not contain are offered by a plugin
repository, the assets of this project's GitHub release `plugins`
(`github:BSteffaniak/bmux` for `bmux plugin repository add`). `release.yml`
packages them with every release, for each target except musl, and signs and
uploads the
index with the bmux it just published. Plugins for the four releases before
stay on offer. `plugin-repository-refresh.yml` signs the index again every
month, because hosts refuse one older than 90 days.

What published builds contain is `bmux_cli`'s `release` feature (musl builds,
which cannot load plugin libraries, contain every plugin);
`python3 scripts/package-marketplace-plugins.py --list` prints the rest. Those
that most people want come first in the marketplace: name them in `featured` in
`scripts/publish-plugin-release.sh`.

The signing key was made once, with:

```sh
bmux plugin repository key bmux-plugins.key   # prints the public key
gh secret set BMUX_PLUGIN_SIGNING_KEY < bmux-plugins.key
```

The file is kept offline. `plugins/marketplace-plugin/repositories.toml` names
the repository and its public key: that builds it into bmux, which trusts it
without asking. Nothing is published without the secret, or when the published
bmux does not trust the key it holds.

This is only about what bmux trusts without asking. Publishing plugins needs no
fork and no change here: anyone can host a repository on a website, in the
releases of any GitHub project or in a folder, and people add it with
`bmux plugin repository add` (see [plugin-ops.md](plugin-ops.md#repositories)).
Someone who distributes a bmux of their own can list their repositories in
`repositories.toml`, or none.

Next to the libraries, a repository can have archives of files that are for
every
system, such as shaders: `DIGEST.tar`, listed with their size and digest in the
signed index like any library. They are plain `ustar` archives with one allowed
spelling, so an installed copy can be checked against the digest of its archive.
Releases with such files are in a list of their own in the index
(`resource_releases`), which a bmux from before skips; the format stays 1. The
Rust
interface is described in `packages/plugin-repository/src/lib.rs`, and the
installed layout in `packages/plugin/src/installed.rs`.

Earlier versions of packages that are only such files stay on offer for ever for
now, also when older builds' libraries are dropped. There are no official ones
yet,
so `release.yml` does not give `scripts/publish-plugin-release.sh` the folder of
them that it can take (`RESOURCES`).

To change the key, publish with `--successor NEW-PUBLIC-KEY` for a while, then
with both keys, and then with the new one. Hosts ask the person before they
trust a new key, and say whether the old one announced it. Release a bmux with
the new key in `repositories.toml` while both keys still sign.

### Explicit installation and slots

`cargo xtask stage` and `cargo xtask install` remain for local builds:
they stage the CLI with the Rust installer and install that payload. For a
staged payload, install the entire verified inventory:

```sh
cargo xtask install /absolute/staged/payload /absolute/install/bin
```

Install each slot version into a fresh version-specific directory and give the
CLI an explicit slot basename:

```sh
cargo xtask install /absolute/staged/payload \
  /absolute/bmux-slots/stable-version/bin --binary-name bmux-stable
```

Set the slot manifest's `binary` to that exact installed `bmux-stable` path.
Do not replace a running slot's files. `installation.json` records the renamed
CLI; `artifacts.json` retains the original release identity. This task does not
rewrite slot configuration, start/stop servers, or change runtime endpoints.

### Packaging validation

```sh
node --test infra/wrangler/test/install.test.mjs
```

These fixtures exercise the Worker's routes and its built-in installers.
Release packaging itself is tested in clippier.

## Channel manifests

Each release publishes `CHANNEL/bmux/latest.json`; the Worker reads it to
resolve `/channels.json` (falling back to the older `CHANNEL/latest.json`).
