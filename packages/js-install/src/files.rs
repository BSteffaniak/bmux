//! Reading, and what a file system does with names.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use crate::error::{Result, io, wrong};

/// The text of a file of at most `most` bytes; `None` if there is none.
pub fn read_text(path: &Path, most: u64) -> Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io("read", path)(error)),
    };
    let mut bytes = Vec::new();
    file.take(most + 1)
        .read_to_end(&mut bytes)
        .map_err(io("read", path))?;
    if bytes.len() as u64 > most {
        return wrong(format!("{} has more than {most} bytes", path.display()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .or_else(|_| wrong(format!("{} is no UTF-8 text", path.display())))
}

/// Which names a file system takes for the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Same {
    pub ignores_case: bool,
    pub normalizes: bool,
}

impl Same {
    /// Tries it out in `directory`, which has to be empty.
    pub fn of(directory: &Path) -> Result<Self> {
        let is_same = |made: &str, asked: &str| {
            let path = directory.join(made);
            File::create_new(&path).map_err(io("create", &path))?;
            let same = directory.join(asked).symlink_metadata().is_ok();
            fs::remove_file(&path).map_err(io("delete", &path))?;
            Ok(same)
        };
        Ok(Self {
            ignores_case: is_same("bmux-case", "BMUX-CASE")?,
            normalizes: is_same("bmux-\u{e9}", "bmux-e\u{301}")?,
        })
    }

    /// The same text for all names that are one.
    pub fn key(self, name: &str) -> Cow<'_, str> {
        let name = if self.normalizes {
            switchy_unicode_normalization::nfc(name)
        } else {
            Cow::Borrowed(name)
        };
        if self.ignores_case && !name.bytes().all(|b| b.is_ascii_lowercase()) {
            // Upper case first: some letters have one in common.
            Cow::Owned(name.to_uppercase().to_lowercase())
        } else {
            name
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Same;

    #[test]
    fn names_that_are_one_have_the_same_key() {
        let plain = Same::default();
        assert_ne!(plain.key("A"), plain.key("a"));
        let both = Same {
            ignores_case: true,
            normalizes: true,
        };
        assert_eq!(both.key("\u{c9}A"), both.key("e\u{301}a"));
        assert_eq!(both.key("STRASSE"), both.key("stra\u{df}e"));
        assert_ne!(both.key("a"), both.key("b"));
    }
}
