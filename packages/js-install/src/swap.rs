//! Puts a new `node_modules` in place of the old one, so that whatever breaks off can be finished
//! or undone. What is there tells how far it came:
//!
//! | Found | Broke off | Repair |
//! |---|---|---|
//! | new without state | before it was complete, or while it was deleted | delete new |
//! | new with state, no old | before the first rename, or at the end of undoing | delete new |
//! | no `node_modules`, old, new says done | between the renames | go on |
//! | no `node_modules`, old, new says scripts due | there, or while undoing | undo |
//! | `node_modules` says scripts due | while scripts ran | undo |
//! | `node_modules` says done | while tidying | go on |
//! | no `node_modules`, only old | should not happen | rename old back |
//! | old, and `node_modules` without state | something else made one since | stop |

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, io, wrong};
use crate::files::read_text;

const CURRENT: &str = "node_modules";
const NEW: &str = ".node_modules.bmux-new";
const OLD: &str = ".node_modules.bmux-old";
/// Where an old directory stays that is kept.
pub const KEPT: &str = "node_modules.old";
const STATE: &str = ".bmux-install";
/// What npm and this leave: the packages that they put there.
pub const LIST: &str = ".package-lock.json";

/// Said of a new directory that is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    /// Install scripts have to run before it counts.
    scripts_due: bool,
    /// The old directory is not deleted.
    keep_old: bool,
}

/// Called before each step that changes something; tests break off there.
pub type Step<'a> = &'a dyn Fn(&str) -> Result<()>;

/// What a repair did, for people.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repaired {
    Nothing,
    Finished,
    Undone,
}

pub struct Swap<'a> {
    project: &'a Path,
    step: Step<'a>,
}

impl<'a> Swap<'a> {
    pub const fn new(project: &'a Path, step: Step<'a>) -> Self {
        Self { project, step }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.project.join(name)
    }

    /// Finishes or undoes an install that broke off.
    ///
    /// # Errors
    ///
    /// * Something cannot be changed, or it is not clear which directory is the right one.
    pub fn repair(&self) -> Result<Repaired> {
        let has_current = is_there(&self.at(CURRENT))?;
        let has_old = is_there(&self.at(OLD))?;
        let current = if has_current {
            self.state(CURRENT)?
        } else {
            None
        };
        if is_there(&self.at(NEW))? {
            let new = self.state(NEW)?;
            return match new {
                _ if has_current && (current.is_some() || has_old) => self.unclear(&[CURRENT, NEW]),
                Some(state) if has_old && !state.scripts_due => {
                    self.rename(NEW, CURRENT)?;
                    self.tidy(state)?;
                    Ok(Repaired::Finished)
                }
                _ if has_old => {
                    self.rename(OLD, CURRENT)?;
                    self.delete_new()?;
                    Ok(Repaired::Undone)
                }
                _ => {
                    self.delete_new()?;
                    Ok(Repaired::Nothing)
                }
            };
        }
        match current {
            Some(state) if state.scripts_due => {
                self.undo()?;
                Ok(Repaired::Undone)
            }
            Some(state) => {
                self.tidy(state)?;
                Ok(Repaired::Finished)
            }
            None if has_old && has_current => self.unclear(&[CURRENT, OLD]),
            None if has_old => {
                self.rename(OLD, CURRENT)?;
                Ok(Repaired::Undone)
            }
            None => Ok(Repaired::Nothing),
        }
    }

    fn unclear<T>(&self, names: &[&str; 2]) -> Result<T> {
        wrong(format!(
            "An install broke off here, and something else has changed node_modules since. Look at \
             {} and {}, and delete the one you do not need",
            self.at(names[0]).display(),
            self.at(names[1]).display()
        ))
    }

    /// Makes the empty new directory.
    ///
    /// # Errors
    ///
    /// * It cannot be made, or is there.
    pub fn begin(&self) -> Result<PathBuf> {
        (self.step)("create new")?;
        let new = self.at(NEW);
        fs::create_dir(&new).map_err(io("create", &new))?;
        Ok(new)
    }

    /// Puts the new directory, which is complete, in place of the old one.
    ///
    /// # Errors
    ///
    /// * A directory cannot be renamed. Then the old one is in its place, or the message says where
    ///   it is.
    pub fn finish(&self, keep_old: bool) -> Result<()> {
        let state = State {
            scripts_due: false,
            keep_old,
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        write_to_disk(&self.at(NEW))?;
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        rustix::fs::sync();
        // Windows has no call for that.
        self.say(NEW, state)?;
        if is_there(&self.at(CURRENT))? {
            self.rename(CURRENT, OLD)?;
        }
        if let Err(error) = self.rename(NEW, CURRENT) {
            // Unless this is where it was to break off, the old one goes back.
            if error != Error::Interrupted && is_there(&self.at(OLD))? {
                self.rename(OLD, CURRENT)?;
                self.delete_new()?;
            }
            return Err(error);
        }
        self.tidy(state)
    }

    /// Back to the old directory, if there was one.
    fn undo(&self) -> Result<()> {
        self.rename(CURRENT, NEW)?;
        if is_there(&self.at(OLD))? {
            self.rename(OLD, CURRENT)?;
        }
        self.delete_new()
    }

    /// Deletes the new directory, its state first.
    ///
    /// # Errors
    ///
    /// * It cannot be deleted.
    pub fn delete_new(&self) -> Result<()> {
        let state = self.at(NEW).join(STATE);
        (self.step)("delete the state of new")?;
        match fs::remove_file(&state) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(io("delete", &state)(error));
            }
            _ => {}
        }
        self.delete(NEW)
    }

    /// What is left once the new directory is in place. All of it can be done twice.
    fn tidy(&self, state: State) -> Result<()> {
        let old = self.at(OLD);
        if is_there(&old)? {
            if !state.keep_old {
                self.move_dot_names()?;
                self.delete(OLD)?;
            } else if is_there(&self.at(KEPT))? {
                return wrong(format!(
                    "The old directory is still {}, as there is a {KEPT}. Rename one of them, then \
                     run this again",
                    old.display()
                ));
            } else {
                self.rename(OLD, KEPT)?;
            }
        }
        (self.step)("delete the state")?;
        let state = self.at(CURRENT).join(STATE);
        fs::remove_file(&state).map_err(io("delete", &state))
    }

    /// Names with a dot that no package has, such as `.cache`, belong to other tools.
    fn move_dot_names(&self) -> Result<()> {
        let old = self.at(OLD);
        for file in fs::read_dir(&old).map_err(io("read", &old))? {
            let name = file.map_err(io("read", &old))?.file_name();
            let is_ours = [".bin", LIST, STATE]
                .iter()
                .any(|own| name == OsStr::new(own));
            let to = self.at(CURRENT).join(&name);
            if !name.as_encoded_bytes().starts_with(b".") || is_ours || is_there(&to)? {
                continue;
            }
            (self.step)("move a dot name")?;
            let from = old.join(&name);
            fs::rename(&from, &to).map_err(io("move", &from))?;
        }
        Ok(())
    }

    fn state(&self, directory: &str) -> Result<Option<State>> {
        let path = self.at(directory).join(STATE);
        let Some(text) = read_text(&path, 1024)? else {
            return Ok(None);
        };
        serde_json::from_str(&text).map(Some).or_else(|_| {
            wrong(format!(
                "{} is of a newer bmux, whose install broke off here. Run that again",
                path.display()
            ))
        })
    }

    /// Writes the state, whole or not at all.
    fn say(&self, directory: &str, state: State) -> Result<()> {
        let path = self.at(directory).join(STATE);
        let part = path.with_extension("part");
        (self.step)("write the state")?;
        let write = || {
            let mut file = File::create(&part)?;
            file.write_all(serde_json::to_string(&state)?.as_bytes())?;
            file.sync_all()?;
            fs::rename(&part, &path)
        };
        write().map_err(io("write", &path))
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        (self.step)(&format!("rename {from} to {to}"))?;
        let (from, to) = (self.at(from), self.at(to));
        fs::rename(&from, &to).map_err(|error| {
            let hint = if cfg!(windows) {
                ". Does a program use a file in it?"
            } else {
                ""
            };
            Error::Message(format!(
                "Cannot rename {} to {}: {error}{hint}",
                from.display(),
                to.display()
            ))
        })
    }

    fn delete(&self, name: &str) -> Result<()> {
        (self.step)(&format!("delete {name}"))?;
        let path = self.at(name);
        fs::remove_dir_all(&path).map_err(io("delete", &path))
    }
}

/// Whether there is something at `path`, a broken link too.
pub fn is_there(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io("read", path)(error)),
    }
}

/// What was written below `directory` survives a loss of power from here on.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn write_to_disk(directory: &Path) -> Result<()> {
    let file = File::open(directory).map_err(io("open", directory))?;
    rustix::fs::syncfs(&file).map_err(|error| io("write", directory)(error.into()))
}

#[cfg(test)]
mod tests {
    use super::{CURRENT, KEPT, NEW, OLD, Repaired, STATE, State, Swap};
    use crate::error::{Error, Result};
    use crate::testing::{Directory, tree};
    use std::cell::Cell;

    /// An old directory with a package and a `.cache`, unless it is the first install.
    fn project(has_old: bool) -> Directory {
        let directory = Directory::new();
        if has_old {
            directory.write(&[
                ("node_modules/a/old", ""),
                ("node_modules/.bin/a", ""),
                ("node_modules/.cache/x", ""),
            ]);
        }
        directory
    }

    fn make_new(directory: &Directory, swap: &Swap<'_>) -> Result<()> {
        swap.begin()?;
        directory.write(&[(&format!("{NEW}/a/new"), "")]);
        Ok(())
    }

    fn is_new(directory: &Directory, has_old: bool, keep: bool) -> bool {
        let mut names = vec!["a/", "a/new"];
        if has_old && !keep {
            names.splice(0..0, [".cache/", ".cache/x"]);
        }
        let mut beside = vec![CURRENT];
        if has_old && keep {
            beside.push(KEPT);
        }
        directory.names() == beside && tree(&directory.path(CURRENT)) == names
    }

    fn is_old(directory: &Directory, has_old: bool) -> bool {
        if !has_old {
            return directory.names().is_empty();
        }
        directory.names() == [CURRENT]
            && tree(&directory.path(CURRENT))
                == [".bin/", ".bin/a", ".cache/", ".cache/x", "a/", "a/old"]
    }

    /// Breaks an install off before each of its steps, and the repair before each of its own.
    /// Then one more repair has to end with the old directory or the new one, whole.
    fn break_off_everywhere(has_old: bool, keep: bool, scripts: bool) -> (usize, usize) {
        let (mut olds, mut news) = (0, 0);
        let limited = |left: &Cell<usize>| {
            if left.get() == 0 {
                return Err(Error::Interrupted);
            }
            left.set(left.get() - 1);
            Ok(())
        };
        for first in 0.. {
            let mut first_ended = false;
            for second in 0.. {
                let directory = project(has_old);
                let project = directory.path("");
                let left = Cell::new(first);
                let step = |_: &str| limited(&left);
                let swap = Swap::new(&project, &step);
                let install = || {
                    make_new(&directory, &swap)?;
                    if scripts {
                        // As far as an install with scripts comes before they end.
                        let state = State {
                            scripts_due: true,
                            keep_old: keep,
                        };
                        swap.say(NEW, state)?;
                        if has_old {
                            swap.rename(CURRENT, OLD)?;
                        }
                        swap.rename(NEW, CURRENT)
                    } else {
                        swap.finish(keep)
                    }
                };
                first_ended = install().is_ok();
                let left = Cell::new(second);
                let step = |_: &str| limited(&left);
                let second_ended = Swap::new(&project, &step).repair().is_ok();
                if !second_ended {
                    Swap::new(&project, &|_| Ok(())).repair().unwrap();
                }
                let what = format!(
                    "{has_old} {keep} {scripts} {first} {second}: {:?}",
                    tree(&project)
                );
                assert!(!scripts || is_old(&directory, has_old), "{what}");
                if is_new(&directory, has_old, keep) {
                    news += 1;
                } else {
                    assert!(is_old(&directory, has_old), "{what}");
                    olds += 1;
                }
                // It is repaired for good.
                let again = Swap::new(&project, &|_| Ok(())).repair();
                assert_eq!(again, Ok(Repaired::Nothing), "{what}");
                if second_ended {
                    break;
                }
            }
            if first_ended {
                break;
            }
        }
        (olds, news)
    }

    #[test]
    fn whatever_breaks_off_is_finished_or_undone() {
        for has_old in [false, true] {
            for keep in [false, true] {
                let (olds, news) = break_off_everywhere(has_old, keep, false);
                assert!(olds > 1 && news > 1, "{olds} {news}");
                let (_, news) = break_off_everywhere(has_old, keep, true);
                assert_eq!(news, 0);
            }
        }
    }

    #[test]
    fn what_something_else_made_is_not_deleted() {
        for files in [
            &[(".node_modules.bmux-old/a/x", ""), ("node_modules/b/y", "")][..],
            &[
                (".node_modules.bmux-old/a/x", ""),
                ("node_modules/b/y", ""),
                (".node_modules.bmux-new/b/y", ""),
            ],
        ] {
            let directory = Directory::new();
            directory.write(files);
            let before = tree(&directory.path(""));
            let error = Swap::new(&directory.path(""), &|_| Ok(()))
                .repair()
                .unwrap_err();
            assert!(error.to_string().contains("delete the one you do not need"));
            assert_eq!(tree(&directory.path("")), before);
        }
        let directory = Directory::new();
        directory.write(&[(".node_modules.bmux-old/a/x", "")]);
        let repaired = Swap::new(&directory.path(""), &|_| Ok(())).repair();
        assert_eq!(repaired, Ok(Repaired::Undone));
        assert_eq!(
            tree(&directory.path("")),
            ["node_modules/", "node_modules/a/", "node_modules/a/x"]
        );
    }

    #[test]
    fn a_state_that_is_not_known_stops() {
        let directory = Directory::new();
        directory.write(&[(
            &format!("{CURRENT}/{STATE}"),
            r#"{"scripts_due":false,"more":1}"#,
        )]);
        let error = Swap::new(&directory.path(""), &|_| Ok(()))
            .repair()
            .unwrap_err();
        assert!(error.to_string().contains("newer bmux"));
    }
}
