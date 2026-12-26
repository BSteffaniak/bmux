//! Archives that were fetched before, by their SHA-512, and the addresses each came from.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha1::Sha1;
use sha2::{Digest as _, Sha512};

use crate::error::{Result, io, wrong};
use crate::plan::{Archive, Hash};

/// Both digests of what passes.
struct Digests {
    strong: Sha512,
    weak: Sha1,
}

impl Digests {
    fn of(
        mut reader: impl Read,
        mut each: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut digests = Self {
            strong: Sha512::new(),
            weak: Sha1::new(),
        };
        let mut buffer = vec![0; 1 << 16];
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => return Ok(digests),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            digests.strong.update(&buffer[..read]);
            digests.weak.update(&buffer[..read]);
            each(&buffer[..read])?;
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

pub struct Store {
    directory: PathBuf,
    count: AtomicU64,
}

impl Store {
    pub const fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            count: AtomicU64::new(0),
        }
    }

    /// Deletes what installs left behind that were killed more than a day ago.
    pub fn tidy(&self) {
        let day = Duration::from_hours(24);
        for file in fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let is_part = file.file_name().as_encoded_bytes().starts_with(b"part-");
            let written = file.metadata().and_then(|file| file.modified());
            let is_old = written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > day));
            if is_part && is_old {
                let _ = fs::remove_file(file.path());
            }
        }
    }

    fn file(&self, digest: &[u8]) -> PathBuf {
        let name = hex(digest);
        self.directory.join(&name[..2]).join(name)
    }

    /// The archive, if it is there and still what it was. One that is damaged goes.
    pub fn open(&self, hash: &Hash) -> Option<File> {
        let Hash::Sha512(digests) = hash else {
            return None;
        };
        digests.iter().find_map(|digest| {
            let path = self.file(digest);
            let mut file = File::open(&path).ok()?;
            let found = Digests::of(&mut file, |_| Ok(())).ok()?;
            if found.strong.finalize()[..] != digest[..] {
                let _ = fs::remove_file(path.with_extension("from"));
                let _ = fs::remove_file(&path);
                return None;
            }
            file.rewind().ok()?;
            Some(file)
        })
    }

    /// Whether the archive with this hash was once fetched from `address` itself. A hash alone
    /// says nothing about where an archive comes from: a project's lock file can name any.
    pub fn came_from(&self, hash: &Hash, address: &str) -> bool {
        let Hash::Sha512(digests) = hash else {
            return false;
        };
        digests.iter().any(|digest| {
            let list = fs::read_to_string(self.file(digest).with_extension("from"));
            list.is_ok_and(|list| list.lines().any(|line| line == address))
        })
    }

    /// Keeps what `reader` gives if it has the hash of `archive`, and opens it. `most` bounds its
    /// bytes. `keep_on` is asked again and again whether to go on.
    ///
    /// # Errors
    ///
    /// * The hash is another one, there is too much, or something cannot be read or written.
    pub fn add(
        &self,
        archive: &Archive,
        reader: impl Read,
        most: u64,
        keep_on: &dyn Fn() -> Result<()>,
    ) -> Result<File> {
        let label = &archive.label;
        fs::create_dir_all(&self.directory).map_err(io("create", &self.directory))?;
        let count = self.count.fetch_add(1, Ordering::Relaxed);
        let part = Part(
            self.directory
                .join(format!("part-{}-{count}", std::process::id())),
        );
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part.0)
            .map_err(io("create", &part.0))?;
        let mut stopped = None;
        let mut size = 0;
        let digests = Digests::of(reader.take(most + 1), |bytes| {
            if let Err(stop) = keep_on() {
                stopped = Some(stop);
                return Err(io::Error::other("stopped"));
            }
            size += bytes.len() as u64;
            file.write_all(bytes)
        });
        if let Some(stop) = stopped {
            return Err(stop);
        }
        let digests = match digests {
            Ok(digests) => digests,
            Err(error) => return wrong(format!("Cannot fetch {label}: {error}")),
        };
        if size > most {
            return wrong(format!("The archive of {label} has more than {most} bytes"));
        }
        let strong = digests.strong.finalize();
        let is_right = match &archive.hash {
            Hash::Sha512(all) => all.iter().any(|digest| digest[..] == strong[..]),
            Hash::Sha1(all) => {
                let weak = digests.weak.finalize();
                all.iter().any(|digest| digest[..] == weak[..])
            }
        };
        if !is_right {
            return wrong(format!(
                "What {} has for {label} is not what the lock file was made with: its hash is \
                 another one",
                archive.address.host_str()
            ));
        }
        self.keep(&strong, &part.0, archive.address.as_str())
            .map_err(io("keep archives in", &self.directory))?;
        file.rewind().map_err(io("read", &part.0))?;
        Ok(file)
    }

    fn keep(&self, digest: &[u8], part: &Path, address: &str) -> io::Result<()> {
        let path = self.file(digest);
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        if !path.exists() {
            fs::rename(part, &path)?;
        }
        // One line each, written at once: others may add theirs meanwhile.
        let from = path.with_extension("from");
        let known = fs::read_to_string(&from).unwrap_or_default();
        if !known.lines().any(|line| line == address) {
            let mut list = OpenOptions::new().create(true).append(true).open(&from)?;
            list.write_all(format!("{address}\n").as_bytes())?;
        }
        Ok(())
    }
}

/// A file that is deleted if it is still there at the end.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
