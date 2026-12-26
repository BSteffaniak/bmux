//! Fetches and unpacks archives, some at a time.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufReader, Read, Seek as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use crate::error::{Error, Result, io as cannot, wrong};
use crate::fetch::{Network, fetch};
use crate::npmrc::Npmrc;
use crate::plan::Archive;
use crate::store::Store;
use crate::unpack::{Bounds, Rules, unpack};

/// Archives that are fetched at the same time.
const WORKERS: usize = 8;

/// What the threads share.
#[derive(Clone)]
pub struct Shared {
    pub interrupted: Arc<AtomicBool>,
    pub network: Arc<dyn Network>,
    pub npmrc: Arc<Npmrc>,
    pub store: Arc<Store>,
    /// Fetch archives although they are in the store, and unpack none.
    pub only_fetch: bool,
    pub bounds: Bounds,
    pub rules: Rules,
    /// Each archive is unpacked into the folder with its number in here.
    pub staging: PathBuf,
}

struct Workers {
    shared: Shared,
    /// One failed, so the others need not go on.
    ended: AtomicBool,
    /// Held for reading by those who write files. Who holds it for writing after `ended` was set
    /// knows that no more come.
    writing: RwLock<()>,
    /// Folders by the archive they need.
    open: Mutex<VecDeque<Vec<(usize, Archive)>>>,
}

/// Unpacks all archives. Threads that wait for the network are left behind if it is interrupted or
/// fails: they write nothing any more.
pub fn unpack_all(
    shared: Shared,
    archives: &[Archive],
    progress: &dyn Fn(usize, usize),
) -> Result<()> {
    let mut jobs: BTreeMap<String, Vec<(usize, Archive)>> = BTreeMap::new();
    for (i, archive) in archives.iter().enumerate() {
        let key = format!("{} {:?}", archive.address.as_str(), archive.hash);
        jobs.entry(key).or_default().push((i, archive.clone()));
    }
    let mut left = jobs.len();
    let mut done = 0;
    progress(0, archives.len());
    let workers = Arc::new(Workers {
        shared,
        ended: AtomicBool::new(false),
        writing: RwLock::new(()),
        open: Mutex::new(jobs.into_values().collect()),
    });
    let (sender, results) = mpsc::channel();
    for _ in 0..WORKERS.min(left) {
        let (own, sender) = (Arc::clone(&workers), sender.clone());
        let work = move || {
            while let Some(job) = own.next() {
                if sender.send(own.run(&job).map(|()| job.len())).is_err() {
                    return;
                }
            }
        };
        let started = std::thread::Builder::new()
            .name("bmux-js-install".to_string())
            .spawn(work);
        if let Err(error) = started {
            workers.end();
            return wrong(format!("Cannot start a thread: {error}"));
        }
    }
    drop(sender);
    while left > 0 {
        let failed = match results.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(count)) => {
                left -= 1;
                done += count;
                progress(done, archives.len());
                None
            }
            Ok(Err(error)) => Some(error),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                Some(Error::Message("Unpacking broke off".to_string()))
            }
        };
        // The threads may have ended for the same reason, before this one looked.
        let failed = workers.goes_on().err().or(failed);
        if let Some(error) = failed {
            workers.end();
            return Err(error);
        }
    }
    Ok(())
}

impl Workers {
    fn next(&self) -> Option<Vec<(usize, Archive)>> {
        self.goes_on().ok()?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.pop_front()
    }

    fn goes_on(&self) -> Result<()> {
        let ends =
            self.shared.interrupted.load(Ordering::Relaxed) || self.ended.load(Ordering::SeqCst);
        if ends {
            Err(Error::Interrupted)
        } else {
            Ok(())
        }
    }

    /// No thread writes into the new directory after this.
    fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
        drop(self.writing.write());
    }

    fn run(&self, job: &[(usize, Archive)]) -> Result<()> {
        let Some((_, archive)) = job.first() else {
            return Ok(());
        };
        let shared = &self.shared;
        let goes_on = || self.goes_on();
        let known = if shared.only_fetch {
            None
        } else {
            shared.store.open(&archive.hash)
        };
        let mut file = if let Some(file) = known {
            file
        } else {
            let Archive { label, address, .. } = archive;
            let body = fetch(&*shared.network, &shared.npmrc, label, address, &goes_on)?;
            let most = shared.bounds.archive_bytes;
            shared.store.add(archive, body, most, &goes_on)?
        };
        if shared.only_fetch {
            return Ok(());
        }
        let _writing = self.writing.read();
        for (i, archive) in job {
            self.goes_on()?;
            let folder = shared.staging.join(i.to_string());
            file.rewind().map_err(cannot("read", &folder))?;
            fs::create_dir(&folder).map_err(cannot("create", &folder))?;
            let reader = Stoppable {
                inner: BufReader::new(&file),
                goes_on: &goes_on,
            };
            let label = &archive.label;
            let result = unpack(reader, label, &folder, shared.bounds, shared.rules);
            self.goes_on()?;
            result?;
        }
        Ok(())
    }
}

/// Ends reading when the install ends.
struct Stoppable<'a, R> {
    inner: R,
    goes_on: &'a dyn Fn() -> Result<()>,
}

impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        (self.goes_on)().map_err(io::Error::other)?;
        self.inner.read(buffer)
    }
}
