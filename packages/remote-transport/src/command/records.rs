//! What a host remembers of the commands devices ran on it: for its owner's
//! audit log, and to tell a device that lost its connection what became of
//! its command.
//!
//! A record names the device, the program and the ending. It never holds the
//! program's arguments, variables, directory, input or output.
//!
//! The newest [`CAPACITY`] are kept, in one private file that every bmux of
//! this user may write (a server, and one that serves a single stream). A bmux
//! holds a lock as long as it runs commands, so another can tell a command that
//! still runs from one whose bmux ended first ([`Ending::Unknown`]).
use super::{Ending, Outcome, Refused, Stopped, Why};
use crate::storage::{self, HeldLock, PrivateDirectory, RecordStore};
use crate::trust::Role;
use bmux_error::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::path::Path;
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

/// Most commands remembered; the oldest that ended are forgotten first.
pub const CAPACITY: usize = 1_000;
/// Most of them that are of commands not let run: a device that may run none
/// can't push out what others need to know of theirs.
const BARRED: usize = 100;
const RECORD: &str = "commands.json";
/// Longest program name, device name and reason kept, in characters.
const MAX_TEXT: usize = 64;

/// Who asks for a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub principal: Uuid,
    /// The device's public key.
    pub key: String,
    /// Its untrusted display name.
    pub name: String,
    pub role: Role,
}

/// One command a device asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Record {
    pub principal: Uuid,
    pub id: String,
    pub device_key: String,
    pub device_name: String,
    pub role: Role,
    /// The program's file name.
    pub program: String,
    /// Unix seconds.
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<Ending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
    /// It was not started, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
    /// Which bmux runs it.
    runner: Uuid,
}

impl Record {
    fn new(caller: &Caller, id: &str, program: &str, runner: Uuid) -> Self {
        // Both kinds of separators: a Windows path is one on a Windows host.
        let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
        Self {
            principal: caller.principal,
            id: id.to_owned(),
            device_key: caller.key.clone(),
            device_name: short(&caller.name),
            role: caller.role,
            program: short(name),
            started_at: crate::trust::now_secs(),
            ended_at: None,
            ending: None,
            stopped: None,
            refused: None,
            runner,
        }
    }

    /// Whether it runs, as far as this record says.
    const fn open(&self) -> bool {
        self.ending.is_none() && self.refused.is_none()
    }
}

/// The start of `text`, without control characters.
fn short(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .take(MAX_TEXT)
        .collect()
}

/// The records of one bmux.
pub struct Records {
    directory: PrivateDirectory,
    store: RecordStore,
    /// This bmux, and the lock that says it is there (once it runs something).
    runner: Uuid,
    lock: Mutex<Option<HeldLock>>,
    /// Endings that could not be written yet (a full disk): the next change or
    /// look writes them, and until then this bmux tells them itself.
    unwritten: Mutex<Vec<Ended>>,
}

/// How a command ended.
#[derive(Clone, PartialEq, Eq)]
struct Ended {
    key: String,
    id: String,
    at: u64,
    ending: Ending,
    stopped: Option<Stopped>,
}

impl Ended {
    fn write(&self, records: &mut [Record]) {
        if let Some(record) = find(records, &self.key, &self.id).filter(|record| record.open()) {
            record.ended_at = Some(self.at);
            record.ending = Some(self.ending);
            record.stopped = self.stopped;
        }
    }
}

impl Records {
    /// Whether a command was ever asked for here: looking creates nothing.
    #[must_use]
    pub fn exist(state_dir: &Path) -> bool {
        storage::exists(&state_dir.join("connections/commands").join(RECORD))
    }

    /// The records under `state_dir`.
    ///
    /// # Errors
    ///
    /// Fails when the private directory can't be opened as owner-only.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let (path, directory) = storage::private_subdirectory(state_dir, "commands")?;
        Ok(Self {
            directory: PrivateDirectory::open(&path)?,
            store: RecordStore::new(directory, RECORD)?,
            runner: Uuid::new_v4(),
            lock: Mutex::new(None),
            unwritten: Mutex::default(),
        })
    }

    fn lock_name(runner: Uuid) -> Result<CString> {
        CString::new(format!("{}.runs", runner.simple())).context("name a lock")
    }

    fn hold(&self) -> Result<()> {
        let mut lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if lock.is_none() {
            let held = storage::try_lock(&self.directory, &Self::lock_name(self.runner)?)?;
            *lock = Some(held.context("another bmux has this one's name")?);
        }
        drop(lock);
        Ok(())
    }

    /// Whether the bmux `runner` ended. Its lock file goes with it.
    fn ended(&self, runner: Uuid) -> Result<bool> {
        if runner == self.runner {
            return Ok(false);
        }
        let name = Self::lock_name(runner)?;
        let Some(held) = storage::try_lock(&self.directory, &name)? else {
            return Ok(false);
        };
        // Its name is never used again, so nobody waits for it.
        self.directory.remove_record(&name)?;
        drop(held);
        Ok(true)
    }

    fn unwritten(&self) -> MutexGuard<'_, Vec<Ended>> {
        self.unwritten
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn change<T>(&self, change: impl FnOnce(&mut Vec<Record>) -> Result<T>) -> Result<T> {
        let ended = self.unwritten().clone();
        let result = self.store.transaction(|bytes| {
            let mut records = parse(bytes.as_deref())?;
            for ended in &ended {
                ended.write(&mut records);
            }
            let result = change(&mut records)?;
            *bytes = Some(serde_json::to_vec(&records)?);
            Ok(result)
        })?;
        self.unwritten().retain(|other| !ended.contains(other));
        Ok(result)
    }

    /// Mark what a bmux that ended left running.
    fn settle(&self, records: &mut [Record]) -> Result<()> {
        let mut runners: Vec<Uuid> = records
            .iter()
            .filter(|record| record.open())
            .map(|record| record.runner)
            .collect();
        runners.sort_unstable();
        runners.dedup();
        for runner in runners {
            if self.ended(runner)? {
                records
                    .iter_mut()
                    .filter(|record| record.runner == runner && record.open())
                    .for_each(|record| record.ending = Some(Ending::Unknown));
            }
        }
        Ok(())
    }

    /// Remember that `caller` runs `program` as `id`, before it is started.
    ///
    /// The inner error refuses an id the caller used before.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written: then nothing may run.
    pub fn begin(
        &self,
        caller: &Caller,
        id: &str,
        program: &str,
    ) -> Result<std::result::Result<(), Refused>> {
        self.hold()?;
        self.change(|records| {
            if find(records, &caller.key, id).is_some() {
                return Ok(Err(Refused::new(
                    Why::IdUsed,
                    "a command by this id was run already",
                )));
            }
            self.settle(records)?;
            add(records, Record::new(caller, id, program, self.runner));
            Ok(Ok(()))
        })
    }

    /// Remember that `caller` was not let run `program`.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written.
    pub fn refuse(&self, caller: &Caller, id: &str, program: &str, why: Refused) -> Result<()> {
        self.change(|records| {
            let mut record = Record::new(caller, id, program, self.runner);
            record.refused = Some(why);
            while records.iter().filter(|record| barred(record)).count() >= BARRED {
                let Some(oldest) = records.iter().position(barred) else {
                    break;
                };
                records.remove(oldest);
            }
            add(records, record);
            Ok(())
        })
    }

    /// Remember that the command `caller` began as `id` could not be started.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written.
    pub fn not_started(&self, caller: &Caller, id: &str, why: Refused) -> Result<()> {
        self.change(|records| {
            if let Some(record) = find(records, &caller.key, id) {
                record.refused = Some(why);
            }
            Ok(())
        })
    }

    /// Remember how the command `caller` began as `id` ended.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written. These records know the
    /// ending all the same, and write it as soon as they can.
    pub fn end(
        &self,
        caller: &Caller,
        id: &str,
        ending: Ending,
        stopped: Option<Stopped>,
    ) -> Result<()> {
        self.unwritten().push(Ended {
            key: caller.key.clone(),
            id: id.to_owned(),
            at: crate::trust::now_secs(),
            ending,
            stopped,
        });
        self.change(|_| Ok(()))
    }

    /// What became of the command that the device of `key` ran as `id`, also under
    /// an earlier pairing.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written.
    pub fn outcome(&self, key: &str, id: &str) -> Result<Option<Outcome>> {
        let mut records = self.settled()?;
        let record = find(&mut records, key, id);
        Ok(record.map(|record| Outcome {
            started_at: record.started_at,
            ended_at: record.ended_at,
            ending: record.ending,
            stopped: record.stopped,
        }))
    }

    /// The newest `limit` records, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the records can't be read or written.
    pub fn newest(&self, limit: usize) -> Result<Vec<Record>> {
        let mut records = self.settled()?;
        records.drain(..records.len().saturating_sub(limit));
        Ok(records)
    }

    fn settled(&self) -> Result<Vec<Record>> {
        // Before the read: what another thread writes meanwhile is in either.
        let ended = self.unwritten().clone();
        if !ended.is_empty() {
            let _ = self.change(|_| Ok(()));
        }
        let mut records = parse(self.store.read()?.as_deref())?;
        for ended in &ended {
            ended.write(&mut records);
        }
        if !records
            .iter()
            .any(|record| record.open() && record.runner != self.runner)
        {
            return Ok(records);
        }
        // Read again under the lock: a command may just have ended.
        self.change(|records| {
            self.settle(records)?;
            Ok(records.clone())
        })
    }
}

impl Drop for Records {
    /// A command still running here ends with this bmux; the lock's file goes
    /// with the first look at its record.
    fn drop(&mut self) {
        // Not in one condition: the change takes this lock too.
        let unwritten = !self.unwritten().is_empty();
        if unwritten && let Err(error) = self.change(|_| Ok(())) {
            switchy_log::warn!(error = %error, "remote.command.not_recorded");
        }
        let lock = self.lock.get_mut().unwrap_or_else(PoisonError::into_inner);
        let Some(held) = lock.take() else {
            return;
        };
        let open = self
            .store
            .read()
            .and_then(|bytes| parse(bytes.as_deref()))
            .is_ok_and(|records| {
                records
                    .iter()
                    .any(|record| record.runner == self.runner && record.open())
            });
        if !open && let Ok(name) = Self::lock_name(self.runner) {
            let _ = self.directory.remove_record(&name);
        }
        drop(held);
    }
}

fn parse(bytes: Option<&[u8]>) -> Result<Vec<Record>> {
    bytes.map_or_else(
        || Ok(Vec::new()),
        |bytes| serde_json::from_slice(bytes).context("the record of commands is unreadable"),
    )
}

/// The command that the device of `key` ran as `id`. One that was refused or could
/// not be started never ran: its id is free still. The device's principal is no
/// name for it: it gets another when it is paired again.
fn find<'a>(records: &'a mut [Record], key: &str, id: &str) -> Option<&'a mut Record> {
    records
        .iter_mut()
        .find(|record| record.device_key == key && record.id == id && record.refused.is_none())
}

/// Whether a record is of a command that was not let run.
fn barred(record: &Record) -> bool {
    record
        .refused
        .as_ref()
        .is_some_and(|refused| matches!(refused.why, Why::NotAllowed | Why::TurnedOff))
}

fn add(records: &mut Vec<Record>, record: Record) {
    while records.len() >= CAPACITY {
        let oldest = records
            .iter()
            .position(|record| !record.open())
            .unwrap_or(0);
        records.remove(oldest);
    }
    records.push(record);
}
