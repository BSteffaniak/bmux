//! Where a repository's files are.

use std::fmt;
use std::path::{Path, PathBuf};

use switchy_url::Url;

use crate::error::{Error, Result, io};
use crate::fs;
use crate::index::INDEX_FILE;

/// Where a repository's files are served from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryLocation {
    /// An `http` or `https` address ending in `/`.
    Http(String),
    /// An absolute path of a local folder.
    Folder(PathBuf),
    /// Plugin libraries without an index.
    Files(PluginFiles),
}

/// Where a plugin's plain library files are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginFiles {
    /// The newest release of a GitHub repository that has some.
    GitHub { owner: String, repository: String },
    /// The `http` or `https` address of one library.
    Http(String),
    /// The absolute path of one library, or of a folder of them.
    Local(PathBuf),
}

impl PluginFiles {
    /// Read what a person typed: `github:OWNER/REPO` or that repository's
    /// address, the `http://` or `https://` address of a library, or an
    /// absolute path.
    ///
    /// # Errors
    ///
    /// Fails for anything else, including a relative path and an address with a
    /// user name, query or fragment.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if switchy_fs::is_absolute(text) {
            return Ok(Self::Local(PathBuf::from(text)));
        }
        if let Some(name) = text.strip_prefix("github:") {
            let (owner, repository) = github_name(name)?;
            return Ok(Self::GitHub { owner, repository });
        }
        let url = http_url(text).ok_or_else(|| {
            invalid(
                "a plugin's files are at github:OWNER/REPO, at an http:// or https:// address \
                 without credentials, or at an absolute path",
            )
        })?;
        if url.scheme() == "https" && url.host_str() == "github.com" {
            let path = url.path().trim_matches('/');
            let name = path
                .strip_suffix("/releases/latest")
                .or_else(|| path.strip_suffix("/releases"))
                .unwrap_or(path);
            if let Ok((owner, repository)) = github_name(name) {
                return Ok(Self::GitHub { owner, repository });
            }
        }
        Ok(Self::Http(url.href().to_owned()))
    }

    /// What to call them, in place of a repository's name.
    pub(crate) fn name(&self) -> String {
        let last = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
        match self {
            Self::GitHub { owner, repository } => format!("{owner}/{repository}"),
            Self::Http(url) => last(url),
            Self::Local(path) => path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
        }
    }

    /// Who published them, as far as the place tells.
    pub(crate) fn publisher(&self) -> String {
        match self {
            Self::GitHub { owner, .. } => owner.clone(),
            Self::Http(url) => {
                http_url(url).map_or_else(|| url.clone(), |url| url.host_str().to_owned())
            }
            Self::Local(_) => "unknown".to_owned(),
        }
    }
}

impl fmt::Display for PluginFiles {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitHub { owner, repository } => {
                write!(formatter, "https://github.com/{owner}/{repository}")
            }
            Self::Http(url) => formatter.write_str(url),
            Self::Local(path) => write!(formatter, "{}", path.display()),
        }
    }
}

/// The two parts of `OWNER/REPO`.
fn github_name(name: &str) -> Result<(String, String)> {
    let part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    match name.split_once('/') {
        Some((owner, repository)) if part(owner) && part(repository) => {
            Ok((owner.to_owned(), repository.to_owned()))
        }
        _ => Err(invalid("write a GitHub repository as github:OWNER/REPO")),
    }
}

impl RepositoryLocation {
    /// Read a location a person typed: an `http://` or `https://` address (of
    /// the folder or its `index.json`), an absolute path, or
    /// `github:OWNER/REPO`, short for that repository's release tagged
    /// `plugins`.
    ///
    /// # Errors
    ///
    /// Fails for anything else, including a relative path and an address with a
    /// user name, query or fragment.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if switchy_fs::is_absolute(text) {
            return Ok(Self::Folder(PathBuf::from(text)));
        }
        if let Some(name) = text.strip_prefix("github:") {
            let (owner, repository) = github_name(name)?;
            return Ok(Self::Http(format!(
                "https://github.com/{owner}/{repository}/releases/download/plugins/"
            )));
        }
        let url = http_url(text).ok_or_else(|| {
            invalid(
                "a repository is an http:// or https:// address without credentials, \
                 an absolute folder path or github:OWNER/REPO",
            )
        })?;
        let href = url.href();
        let base = href.strip_suffix(INDEX_FILE).unwrap_or(href);
        let slash = if base.ends_with('/') { "" } else { "/" };
        Ok(Self::Http(format!("{base}{slash}")))
    }

    /// The location with a folder's links resolved, so one folder is one
    /// repository however it was written.
    pub(crate) fn resolved(self) -> Result<Self> {
        let resolve = |path: PathBuf| {
            let resolved = fs::canonicalize(&path).map_err(io(&path))?;
            if resolved.to_str().is_none() {
                return Err(invalid("a path plugins come from must be valid Unicode"));
            }
            Ok(resolved)
        };
        Ok(match self {
            Self::Folder(path) => Self::Folder(resolve(path)?),
            Self::Files(PluginFiles::Local(path)) => {
                Self::Files(PluginFiles::Local(resolve(path)?))
            }
            Self::Http(_) | Self::Files(_) => self,
        })
    }

    /// The repository's identifier: it depends only on the location, so an
    /// installed plugin stays pinned to its repository when the user removes the
    /// repository and adds it again.
    #[must_use]
    pub fn id(&self) -> String {
        // A folder can be a repository and hold plain files.
        let kind = if matches!(self, Self::Files(_)) {
            "files "
        } else {
            ""
        };
        let mut digest = switchy_digest::sha256_hex(format!("{kind}{self}"));
        digest.truncate(16);
        digest
    }

    /// Whether what is there may be unsigned: a folder of this machine, or
    /// plain files, which have nothing to sign.
    pub(crate) const fn may_be_unsigned(&self) -> bool {
        matches!(self, Self::Folder(_) | Self::Files(_))
    }

    /// The folder its files are in, when they are on this machine.
    pub(crate) fn folder(&self) -> Option<&Path> {
        match self {
            Self::Folder(path) => Some(path),
            Self::Files(PluginFiles::Local(path)) if fs::is_dir(path) => Some(path),
            Self::Files(PluginFiles::Local(path)) => path.parent(),
            Self::Http(_) | Self::Files(_) => None,
        }
    }
}

impl fmt::Display for RepositoryLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(url) => formatter.write_str(url),
            Self::Folder(path) => write!(formatter, "{}", path.display()),
            Self::Files(files) => write!(formatter, "{files}"),
        }
    }
}

/// An `http` or `https` URL without credentials, query or fragment.
pub fn http_url(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_empty()
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then_some(url)
}

fn invalid(reason: &str) -> Error {
    Error::Location(reason.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_have_one_spelling() {
        let url = |text: &str| RepositoryLocation::parse(text).map(|at| at.to_string());
        for text in [
            "https://plugins.example/a",
            "https://plugins.example/a/",
            "https://PLUGINS.example:443/a/index.json",
        ] {
            assert_eq!(url(text).unwrap(), "https://plugins.example/a/");
        }
        assert_eq!(
            url("http://10.0.0.2:8080").unwrap(),
            "http://10.0.0.2:8080/"
        );
        assert_eq!(
            url("github:owner/repo").unwrap(),
            "https://github.com/owner/repo/releases/download/plugins/"
        );
        for text in [
            "",
            "plugins",
            "../plugins",
            "ftp://plugins.example/",
            "file:///plugins",
            "https://user:secret@plugins.example/",
            "https://plugins.example/?a=b",
            "https://plugins.example/#a",
            "github:owner",
            "github:owner/..",
            "github:owner/repo/more",
        ] {
            assert!(url(text).is_err(), "{text}");
        }
    }

    #[test]
    fn plain_files_have_one_spelling_too() {
        let files = |text: &str| PluginFiles::parse(text).map(|at| at.to_string());
        for text in [
            "github:owner/repo",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo/",
            "https://github.com/owner/repo/releases",
            "https://github.com/owner/repo/releases/latest",
        ] {
            assert_eq!(files(text).unwrap(), "https://github.com/owner/repo");
        }
        let one = "https://github.com/owner/repo/releases/download/v1/libcool.so";
        assert_eq!(files(one).unwrap(), one);
        let one = PluginFiles::parse(one).unwrap();
        assert_eq!(
            (one.name(), one.publisher()),
            ("libcool.so".to_owned(), "github.com".to_owned())
        );
        for text in [
            "libcool.so",
            "example.plugin",
            "github:owner",
            "github:../repo",
            "https://user:secret@plugins.example/libcool.so",
            "file:///libcool.so",
        ] {
            assert!(files(text).is_err(), "{text}");
        }
        // The same folder as a repository and as plain files.
        let folder = PathBuf::from("/plugins");
        assert_ne!(
            RepositoryLocation::Folder(folder.clone()).id(),
            RepositoryLocation::Files(PluginFiles::Local(folder)).id()
        );
    }
}
