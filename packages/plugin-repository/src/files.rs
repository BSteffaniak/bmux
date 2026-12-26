//! Plain plugin libraries, read as if a repository offered them.
//!
//! An author only puts the libraries somewhere: in a GitHub release, on a
//! website or on a disk. What an index would say about them is in the records
//! inside them, so one is made here, unsigned, and the rest of the crate works
//! with it as with any other.
//!
//! File names only save downloads: a name that says it is for another system is
//! skipped. What a library runs on is read from its header.

use std::collections::BTreeMap;
use std::fs;

use serde::Deserialize;

use crate::error::{Error, Result, io};
use crate::index::{Artifact, INDEX_FILE, INDEX_FORMAT, Index, is_file_name, sign_index};
use crate::inspect::inspect;
use crate::location::{PluginFiles, RepositoryLocation};
use crate::publish::list_library;
use crate::repositories::Inner;
use crate::state::Repository;

/// More libraries for one system than any release has.
const MAX_FILES: usize = 64;
/// The files' own source is asked instead of an expiry date.
const NEVER: u64 = 100 * 365 * 24 * 60 * 60;
/// The compatibility of a library that needs one exact host build. It does not
/// say which, so no host takes it from here.
const UNKNOWN_BUILD: &str = "unknown-build";

/// The index made of plain files.
#[derive(Debug, Clone)]
pub struct FilesIndex {
    pub location: RepositoryLocation,
    pub bytes: Vec<u8>,
    /// Tells these files from later ones.
    pub seen: String,
}

struct Found {
    files: Vec<PlainFile>,
    seen: String,
}

struct PlainFile {
    name: String,
    /// What an index would call it: a name in the folder or an address.
    file: String,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    updated_at: String,
}

impl Inner {
    /// Read the libraries at `repository` that run here. `None` when they are
    /// those its last good index was made of.
    pub fn read_files(
        &self,
        repository: &Repository,
        files: &PluginFiles,
    ) -> Result<Option<FilesIndex>> {
        let target = &self.config.target;
        let found = self.find_files(files)?;
        if matches!(files, PluginFiles::GitHub { .. })
            && repository.record.files.as_ref() == Some(&found.seen)
            && self.cached_index(repository).is_ok()
        {
            return Ok(None);
        }
        if found.files.len() > MAX_FILES {
            return Err(Error::Files(format!("{files} has too many libraries")));
        }
        let mut releases = BTreeMap::new();
        let mut skipped = String::new();
        for file in &found.files {
            let bytes = self.read_file(&repository.location, file)?;
            let facts = match inspect(&bytes) {
                Ok(facts) if runs_on(&bytes, target) => facts,
                Ok(_) => {
                    skipped = format!(": {} is for another one", file.name);
                    continue;
                }
                Err(error) => {
                    skipped = format!(": {}: {error}", file.name);
                    continue;
                }
            };
            let artifact = Artifact {
                target: target.clone(),
                component: facts.component,
                file: file.file.clone(),
                size: bytes.len() as u64,
                library_sha256: facts.library_sha256.clone(),
                declaration_sha256: facts.declaration_sha256.clone(),
                abi_version: facts.abi_version,
                abi_capabilities: facts.abi_capabilities,
                compatibility: facts.compatibility(UNKNOWN_BUILD),
            };
            list_library(&mut releases, &facts, &files.publisher(), artifact)
                .map_err(|reason| Error::Files(format!("{files}: {reason}")))?;
        }
        if releases.is_empty() {
            return Err(Error::Files(format!(
                "{files} has no plugin for this system ({target}){skipped}"
            )));
        }
        let now = self.config.clock.now();
        let index = Index {
            format: INDEX_FORMAT,
            name: files.name(),
            description: String::new(),
            // Files have no revision of their own; later ones get a higher one.
            revision: repository
                .record
                .revision
                .map_or(now, |seen| now.max(seen.saturating_add(1))),
            issued_at: now,
            expires_at: now.saturating_add(NEVER),
            successor: None,
            featured: Vec::new(),
            plugins: releases.into_values().collect(),
        };
        Ok(Some(FilesIndex {
            location: repository.location.clone(),
            bytes: sign_index(&index, &[])?,
            seen: found.seen,
        }))
    }

    fn read_file(&self, location: &RepositoryLocation, file: &PlainFile) -> Result<Vec<u8>> {
        let limit = self.config.limits.library_bytes;
        match file.size {
            Some(size) if size > limit => Err(Error::TooLarge {
                what: file.name.clone(),
                limit,
            }),
            Some(size) => self.fetcher.file(location, &file.file, size, &|_| {}),
            None => self.fetcher.whole(location, &file.file, &file.name, limit),
        }
    }

    /// The libraries that may be for this system, going by their names.
    fn find_files(&self, files: &PluginFiles) -> Result<Found> {
        let one = |name: &str, file: &str| {
            Ok(Found {
                files: vec![PlainFile {
                    name: name.to_owned(),
                    file: file.to_owned(),
                    size: None,
                }],
                seen: String::new(),
            })
        };
        match files {
            PluginFiles::GitHub { owner, repository } => self.find_release(owner, repository),
            PluginFiles::Http(url) => one(&files.name(), url),
            PluginFiles::Local(path) if path.join(INDEX_FILE).is_file() => {
                Err(is_repository(files))
            }
            PluginFiles::Local(path) if path.is_dir() => {
                let mut found = Vec::new();
                for entry in fs::read_dir(path).map_err(io(path))? {
                    let name = entry.map_err(io(path))?.file_name();
                    let name = name.to_string_lossy();
                    if is_file_name(&name) && may_run_on(&name, &self.config.target) {
                        found.push(PlainFile {
                            name: name.clone().into_owned(),
                            file: name.into_owned(),
                            size: None,
                        });
                    }
                }
                found.sort_by(|left, right| left.name.cmp(&right.name));
                Ok(Found {
                    files: found,
                    seen: String::new(),
                })
            }
            PluginFiles::Local(_) => {
                let name = files.name();
                if !is_file_name(&name) {
                    return Err(Error::Files(format!(
                        "rename {files} first: only letters, digits, '-', '_' and '.' can be in \
                         the name of a plugin's file"
                    )));
                }
                one(&name, &name)
            }
        }
    }

    /// The files of the newest release that has some for this system, one that
    /// is not marked as a pre-release if there is one.
    fn find_release(&self, owner: &str, repository: &str) -> Result<Found> {
        let url = format!(
            "{}/repos/{owner}/{repository}/releases?per_page=30",
            self.config.github_api
        );
        let location = RepositoryLocation::Http(url.clone());
        let limit = self.config.limits.index_bytes;
        let place = PluginFiles::GitHub {
            owner: owner.to_owned(),
            repository: repository.to_owned(),
        };
        let bytes = self
            .fetcher
            .whole(&location, &url, "the list of releases", limit)
            .map_err(|error| match error {
                Error::Http { reason, .. } if reason.contains("404") => {
                    Error::Files(format!("{place} does not exist or is not public"))
                }
                error => error,
            })?;
        let mut releases: Vec<GitHubRelease> = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Files(format!("{url} did not answer with a list of releases")))?;
        // Files with an index are to be used with it.
        let all = releases.len();
        releases.retain(|release| release.assets.iter().all(|asset| asset.name != INDEX_FILE));
        let has_index = releases.len() < all;
        for release in &mut releases {
            release
                .assets
                .retain(|asset| may_run_on(&asset.name, &self.config.target));
        }
        releases.retain(|release| !release.draft && !release.assets.is_empty());
        // Newest first already, which a stable sort keeps.
        releases.sort_by_key(|release| release.prerelease);
        if releases.is_empty() && has_index {
            return Err(is_repository(&place));
        }
        let assets = releases
            .into_iter()
            .next()
            .map_or_else(Vec::new, |release| release.assets);
        let seen: Vec<_> = assets
            .iter()
            .map(|asset| (&asset.browser_download_url, asset.size, &asset.updated_at))
            .collect();
        let seen = switchy_digest::sha256_hex(format!("{seen:?}"));
        Ok(Found {
            seen,
            files: assets
                .into_iter()
                .map(|asset| PlainFile {
                    name: asset.name,
                    file: asset.browser_download_url,
                    size: Some(asset.size),
                })
                .collect(),
        })
    }
}

/// Files with an index are to be used with it, which may be signed.
fn is_repository(files: &PluginFiles) -> Error {
    Error::Files(format!(
        "{files} offers its plugins as a repository; add that instead"
    ))
}

/// Whether a file of this name can be a library for `target`: it has the
/// system's extension and names no other system or processor.
fn may_run_on(name: &str, target: &str) -> bool {
    const PROCESSORS: [(&str, &[&str]); 5] = [
        ("x86_64", &["x86_64", "x86-64", "amd64", "x64"]),
        ("aarch64", &["aarch64", "arm64"]),
        ("i686", &["i686", "i386"]),
        ("armv7", &["armv7", "armhf"]),
        ("riscv64", &["riscv64"]),
    ];
    // Systems that share an extension with another.
    const SYSTEMS: [&str; 4] = ["android", "freebsd", "musl", "ios"];
    let name = name.to_ascii_lowercase();
    let extension = if target.contains("windows") {
        ".dll"
    } else if target.contains("apple") {
        ".dylib"
    } else {
        ".so"
    };
    let mentions = |word: &str| {
        name.split(|byte: char| !byte.is_ascii_alphanumeric())
            .any(|part| part == word)
    };
    let mut named = PROCESSORS
        .iter()
        .filter(|(_, words)| words.iter().any(|word| name.contains(word)))
        .peekable();
    name.ends_with(extension)
        && (named.peek().is_none() || named.any(|(processor, _)| target.starts_with(processor)))
        && SYSTEMS
            .iter()
            .all(|system| !mentions(system) || target.contains(system))
}

/// Whether the header of `library` is for the system and processor of
/// `target`, as far as it tells.
fn runs_on(library: &[u8], target: &str) -> bool {
    let number = |at: usize, length: usize| {
        library.get(at..at.checked_add(length)?).map(|bytes| {
            bytes
                .iter()
                .rev()
                .fold(0_u32, |number, byte| (number << 8) | u32::from(*byte))
        })
    };
    let (system, machine, [x86_64, aarch64]) = match library.get(..4) {
        Some([0x7f, b'E', b'L', b'F']) => (
            !target.contains("windows") && !target.contains("apple"),
            number(18, 2),
            [62, 183],
        ),
        Some([b'M', b'Z', ..]) => (
            target.contains("windows"),
            number(0x3c, 4)
                .and_then(|at| usize::try_from(at).ok()?.checked_add(4))
                .and_then(|at| number(at, 2)),
            [0x8664, 0xaa64],
        ),
        Some([0xcf, 0xfa, 0xed, 0xfe]) => (
            target.contains("apple"),
            number(4, 4),
            [0x0100_0007, 0x0100_000c],
        ),
        // A universal library, whose parts the system chooses from.
        _ => return target.contains("apple"),
    };
    system
        && match target.split('-').next() {
            Some("x86_64") => machine == Some(x86_64),
            Some("aarch64") => machine == Some(aarch64),
            _ => machine != Some(x86_64) && machine != Some(aarch64),
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const MAC: &str = "aarch64-apple-darwin";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";

    #[test]
    fn names_leave_out_what_is_for_other_systems() {
        for (name, targets) in [
            ("libcool.so", &[LINUX][..]),
            ("cool-x86_64-unknown-linux-gnu.so", &[LINUX]),
            ("cool-linux-amd64.so", &[LINUX]),
            ("cool-aarch64-unknown-linux-gnu.so", &[]),
            ("cool-x86_64-unknown-linux-musl.so", &[]),
            ("libcool.dylib", &[MAC]),
            ("cool-macos-ARM64.dylib", &[MAC]),
            ("cool-macos-x64.dylib", &[]),
            ("cool-universal-x86_64-arm64.dylib", &[MAC]),
            ("cool.dll", &[WINDOWS]),
            ("cool-win-arm64.dll", &[]),
            // Not about iOS.
            ("audios.dylib", &[MAC]),
            ("cool.tar.gz", &[]),
            ("cool.so.sha256", &[]),
        ] {
            let found: Vec<_> = [LINUX, MAC, WINDOWS]
                .into_iter()
                .filter(|target| may_run_on(name, target))
                .collect();
            assert_eq!(found, targets, "{name}");
        }
    }

    #[test]
    fn headers_say_what_a_library_runs_on() {
        let mut elf = vec![0x7f, b'E', b'L', b'F', 2, 1];
        elf.resize(18, 0);
        elf.extend([62, 0]);
        let mut pe = vec![b'M', b'Z'];
        pe.resize(0x3c, 0);
        pe.extend([0x40, 0, 0, 0, b'P', b'E', 0, 0, 0x64, 0x86]);
        let mach = [0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1];
        let universal = [0xca, 0xfe, 0xba, 0xbe];
        for (library, target) in [
            (&elf[..], LINUX),
            (&pe, WINDOWS),
            (&mach, MAC),
            (&universal, MAC),
        ] {
            for other in [LINUX, WINDOWS, MAC] {
                assert_eq!(runs_on(library, other), other == target, "{other}");
            }
        }
        assert!(!runs_on(&elf, "aarch64-unknown-linux-gnu"));
        assert!(!runs_on(&elf, "riscv64gc-unknown-linux-gnu"));
        assert!(!runs_on(&elf[..10], LINUX));
    }
}
