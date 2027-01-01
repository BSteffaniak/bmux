//! Bounded reads of a repository's files.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

#[cfg(not(feature = "simulator"))]
use switchy_http::blocking::{Client, Response};
#[cfg(not(feature = "simulator"))]
use switchy_thread::sync::OnceLock;

use crate::error::{Error, Result, io};
use crate::fs;
use crate::index::{INDEX_FILE, is_file_name};
use crate::location::RepositoryLocation;
use crate::text::clean;

#[cfg(not(feature = "simulator"))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const INDEX_TIMEOUT: Duration = Duration::from_secs(60);
/// The slowest sustained download waited for.
const MIN_BYTES_PER_SECOND: u64 = 32 * 1024;

/// Reads repository files over HTTP or from a folder.
#[derive(Debug, Default)]
pub struct Fetcher {
    #[cfg_attr(
        feature = "simulator",
        expect(dead_code, reason = "no server is asked")
    )]
    user_agent: Option<String>,
    #[cfg(not(feature = "simulator"))]
    client: OnceLock<Client>,
}

impl Fetcher {
    pub const fn new(user_agent: Option<String>) -> Self {
        Self {
            user_agent,
            #[cfg(not(feature = "simulator"))]
            client: OnceLock::new(),
        }
    }

    /// The bytes of the repository's index, at most `limit`.
    pub fn index(&self, location: &RepositoryLocation, limit: u64) -> Result<Vec<u8>> {
        self.whole(location, INDEX_FILE, "the repository index", limit)
    }

    /// The bytes of `file`, called `what` when there are more than `limit`.
    pub fn whole(
        &self,
        location: &RepositoryLocation,
        file: &str,
        what: &str,
        limit: u64,
    ) -> Result<Vec<u8>> {
        let too_large = || Error::TooLarge {
            what: what.to_owned(),
            limit,
        };
        let timeout = INDEX_TIMEOUT + Duration::from_secs(limit / MIN_BYTES_PER_SECOND);
        let (reader, length, name) = self.open(location, file, timeout)?;
        if length.is_some_and(|length| length > limit) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        reader
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| read_error(location, &name, error))?;
        if bytes.len() as u64 > limit {
            return Err(too_large());
        }
        Ok(bytes)
    }

    /// The bytes of `file`, which must be exactly `size` long; no more are read.
    /// They stay in memory, so nothing unchecked reaches a disk. `arrived` is
    /// told how many there are so far.
    pub fn file(
        &self,
        location: &RepositoryLocation,
        file: &str,
        size: u64,
        arrived: &dyn Fn(u64),
    ) -> Result<Vec<u8>> {
        let wrong_size = |actual| Error::Size {
            file: file.to_owned(),
            expected: size,
            actual,
        };
        let timeout = INDEX_TIMEOUT + Duration::from_secs(size / MIN_BYTES_PER_SECOND);
        let (reader, length, name) = self.open(location, file, timeout)?;
        if let Some(length) = length.filter(|length| *length != size) {
            return Err(wrong_size(length));
        }
        let mut bytes = Vec::new();
        Counted {
            reader: reader.take(size.saturating_add(1)),
            count: 0,
            arrived,
        }
        .read_to_end(&mut bytes)
        .map_err(|error| read_error(location, &name, error))?;
        if bytes.len() as u64 != size {
            return Err(wrong_size(bytes.len() as u64));
        }
        Ok(bytes)
    }

    /// A reader of `file`, its length when known, and its full name.
    fn open(
        &self,
        location: &RepositoryLocation,
        file: &str,
        timeout: Duration,
    ) -> Result<(Box<dyn Read>, Option<u64>, String)> {
        match (location.folder(), location) {
            (Some(folder), _) => {
                if !is_file_name(file) {
                    return Err(Error::Index(
                        "a local folder's index names a file outside it".into(),
                    ));
                }
                let path = folder.join(file);
                let metadata = fs::metadata(&path).map_err(io(&path))?;
                if !metadata.is_file() {
                    return Err(io(&path)(std::io::Error::other("not a regular file")));
                }
                let reader = fs::File::open(&path).map_err(io(&path))?;
                let name = path.display().to_string();
                Ok((Box::new(reader), Some(metadata.len()), name))
            }
            (None, location) => {
                let url = match location {
                    RepositoryLocation::Http(base) if is_file_name(file) => {
                        format!("{base}{file}")
                    }
                    _ => file.to_owned(),
                };
                let (reader, length) = self.get(&url, timeout)?;
                Ok((reader, length, url))
            }
        }
    }

    /// Ask for `url`: a reader of the answer, and its length when known.
    #[cfg(not(feature = "simulator"))]
    fn get(&self, url: &str, timeout: Duration) -> Result<(Box<dyn Read>, Option<u64>)> {
        let response = self
            .client()
            .and_then(|client| client.get(url).timeout(timeout).send())
            .and_then(Response::error_for_status)
            .map_err(|error| http_error(url, &error))?;
        let length = response.content_length();
        Ok((Box::new(response), length))
    }

    /// No simulated machine has web servers in its reach.
    #[cfg(feature = "simulator")]
    #[allow(clippy::unused_self, reason = "the same call as without a simulation")]
    fn get(&self, url: &str, _timeout: Duration) -> Result<(Box<dyn Read>, Option<u64>)> {
        Err(http_error(url, &"the network cannot be reached"))
    }

    #[cfg(not(feature = "simulator"))]
    fn client(&self) -> Result<&Client, switchy_http::blocking::Error> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let mut builder = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect_limit(5);
        if let Some(user_agent) = &self.user_agent {
            builder = builder.user_agent(user_agent);
        }
        let client = builder.build()?;
        Ok(self.client.get_or_init(|| client))
    }
}

/// A reader that says how much was read.
struct Counted<'a, R> {
    reader: R,
    count: u64,
    arrived: &'a dyn Fn(u64),
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buffer)?;
        self.count += read as u64;
        (self.arrived)(self.count);
        Ok(read)
    }
}

fn read_error(location: &RepositoryLocation, name: &str, error: std::io::Error) -> Error {
    if location.folder().is_some() {
        io(Path::new(name))(error)
    } else {
        http_error(name, &error)
    }
}

fn http_error(url: &str, reason: &impl ToString) -> Error {
    Error::Http {
        url: clean(url, 500),
        reason: clean(&reason.to_string(), 300),
    }
}
