//! Where a repository's files are.

use std::fmt;
use std::path::{Path, PathBuf};

use switchy_url::Url;

use crate::error::{Error, Result, io};
use crate::index::INDEX_FILE;

/// Where a repository's files are served from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryLocation {
    /// An `http` or `https` address ending in `/`.
    Http(String),
    /// An absolute path of a local folder.
    Folder(PathBuf),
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
        if Path::new(text).is_absolute() {
            return Ok(Self::Folder(PathBuf::from(text)));
        }
        if let Some(name) = text.strip_prefix("github:") {
            let part = |part: &str| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            };
            return match name.split_once('/') {
                Some((owner, repository)) if part(owner) && part(repository) => Ok(Self::Http(
                    format!("https://github.com/{owner}/{repository}/releases/download/plugins/"),
                )),
                _ => Err(invalid("write a GitHub repository as github:OWNER/REPO")),
            };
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
        match self {
            Self::Folder(path) => {
                let resolved = path.canonicalize().map_err(io(&path))?;
                if resolved.to_str().is_none() {
                    return Err(invalid("a repository folder's path must be valid Unicode"));
                }
                Ok(Self::Folder(resolved))
            }
            Self::Http(_) => Ok(self),
        }
    }

    /// The repository's identifier: it depends only on the location, so an
    /// installed plugin stays pinned to its repository when the user removes the
    /// repository and adds it again.
    #[must_use]
    pub fn id(&self) -> String {
        let mut digest = switchy_digest::sha256_hex(self.to_string());
        digest.truncate(16);
        digest
    }

    pub(crate) const fn is_folder(&self) -> bool {
        matches!(self, Self::Folder(_))
    }
}

impl fmt::Display for RepositoryLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(url) => formatter.write_str(url),
            Self::Folder(path) => write!(formatter, "{}", path.display()),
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
}
