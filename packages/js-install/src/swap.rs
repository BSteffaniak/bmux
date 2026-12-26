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
//!
//! All of these names can also come with a project that somebody made to do harm. So before anything
//! changes, each has to be a directory or absent, not a link, and the state a file ([`Swap::check`]);
//! and nothing is taken for ours unless an install of this person broke off here, whose mark a state
//! has to have ([`crate::journal`]).

use std::cell::RefCell;
use std::collections::BTreeSet;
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    /// Whose install it is.
    mark: String,
    /// Install scripts have to run before it counts.
    scripts_due: bool,
    /// The old directory is not deleted.
    keep_old: bool,
}

/// Called before each step that changes something; tests break off there.
pub type Step<'a> = &'a dyn Fn(&str) -> Result<()>;

/// What a repair did, for people.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repaired {
    #[default]
    Nothing,
    Finished,
    Undone,
}

pub struct Swap<'a> {
    project: &'a Path,
    /// That of the install that broke off or that is running; empty if there is none.
    mark: &'a str,
    step: Step<'a>,
    /// Names with a dot that the old directory had and that went with it, as the new one has them.
    lost: RefCell<BTreeSet<String>>,
}

impl<'a> Swap<'a> {
    pub const fn new(project: &'a Path, mark: &'a str, step: Step<'a>) -> Self {
        Self {
            project,
            mark,
            step,
            lost: RefCell::new(BTreeSet::new()),
        }
    }

    pub fn lost(&self) -> BTreeSet<String> {
        self.lost.borrow().clone()
    }

    fn at(&self, name: &str) -> PathBuf {
        self.project.join(name)
    }

    /// Everything that reads, moves or deletes something goes through this first: our names are
    /// directories or absent, and the state in them is a file or absent. A link could lead
    /// anywhere.
    fn check(&self) -> Result<()> {
        for name in [CURRENT, NEW, OLD] {
            let path = self.at(name);
            let state = path.join(STATE);
            let is_directory = kind(&path)?.map(|kind| kind.is_dir());
            if is_directory == Some(false) {
                return not_touched(&path, "directory");
            }
            // Only then: the path leads through the directory.
            if is_directory == Some(true) && kind(&state)?.is_some_and(|kind| !kind.is_file()) {
                return not_touched(&state, "file");
            }
        }
        Ok(())
    }

    /// Finishes or undoes an install that broke off.
    ///
    /// # Errors
    ///
    /// * Something cannot be changed, or it is not clear which directory is the right one.
    pub fn repair(&self) -> Result<Repaired> {
        self.check()?;
        if self.mark.is_empty() {
            for path in [self.at(NEW), self.at(OLD), self.at(CURRENT).join(STATE)] {
                if is_there(&path)? {
                    return not_ours(&path);
                }
            }
            return Ok(Repaired::Nothing);
        }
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
                    self.tidy(state.keep_old)?;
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
                self.tidy(state.keep_old)?;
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

    /// Puts the new directory, which is complete, in place of the old one, which goes.
    ///
    /// # Errors
    ///
    /// * As [`Self::place`]; or something cannot be tidied up.
    pub fn finish(&self, keep_old: bool) -> Result<()> {
        self.place(keep_old, false)?;
        self.tidy(keep_old)
    }

    /// Install scripts have run in the new directory, so the old one goes.
    ///
    /// # Errors
    ///
    /// * Something cannot be written or tidied up.
    pub fn scripts_ran(&self, keep_old: bool) -> Result<()> {
        self.check()?;
        write_to_disk(&self.at(CURRENT))?;
        self.say(CURRENT, &self.state_of(keep_old, false))?;
        self.tidy(keep_old)
    }

    fn state_of(&self, keep_old: bool, scripts_due: bool) -> State {
        State {
            mark: self.mark.to_string(),
            scripts_due,
            keep_old,
        }
    }

    /// Puts the new directory in place of the old one, which stays beside it.
    ///
    /// # Errors
    ///
    /// * A directory cannot be renamed. Then the old one is in its place, or the message says where
    ///   it is.
    pub fn place(&self, keep_old: bool, scripts_due: bool) -> Result<()> {
        self.check()?;
        write_to_disk(&self.at(NEW))?;
        self.say(NEW, &self.state_of(keep_old, scripts_due))?;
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
        Ok(())
    }

    /// Back to the old directory, if there was one.
    ///
    /// # Errors
    ///
    /// * A directory cannot be renamed or deleted. The next install tries again.
    pub fn undo(&self) -> Result<()> {
        self.check()?;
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
        self.check()?;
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
    fn tidy(&self, keep_old: bool) -> Result<()> {
        self.check()?;
        let old = self.at(OLD);
        if is_there(&old)? {
            if !keep_old {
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
            if !name.as_encoded_bytes().starts_with(b".") || is_ours {
                continue;
            }
            if is_there(&to)? {
                let name = name.to_string_lossy().into_owned();
                self.lost.borrow_mut().insert(name);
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
        match serde_json::from_str::<State>(&text) {
            Ok(state) if state.mark == self.mark => Ok(Some(state)),
            Ok(_) => not_ours(&path),
            Err(_) => wrong(format!(
                "{} is of another version of bmux, whose install broke off here, or came with the \
                 project",
                path.display()
            )),
        }
    }

    /// Writes the state, whole or not at all.
    fn say(&self, directory: &str, state: &State) -> Result<()> {
        let path = self.at(directory).join(STATE);
        let part = path.with_extension("part");
        (self.step)("write the state")?;
        let write = || {
            let mut file = File::create(&part)?;
            file.write_all(serde_json::to_string(state)?.as_bytes())?;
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

fn not_touched<T>(path: &Path, what: &str) -> Result<T> {
    wrong(format!(
        "{} is no {what} but a link or something else. bmux js install does not touch it; delete \
         it if you do not need it",
        path.display()
    ))
}

fn not_ours<T>(path: &Path) -> Result<T> {
    wrong(format!(
        "{} was not left by an install that you ran here: it may have come with the project. \
         Delete it if you do not need it",
        path.display()
    ))
}

/// What is at `path` itself, if anything: links are not followed.
fn kind(path: &Path) -> Result<Option<fs::FileType>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata.file_type())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io("read", path)(error)),
    }
}

/// Whether there is something at `path`, a broken link too.
pub fn is_there(path: &Path) -> Result<bool> {
    Ok(kind(path)?.is_some())
}

/// What was written below `directory` survives a loss of power from here on. Windows has no call for
/// that. This waits for what every program wrote to the file system, so the tests do without.
#[allow(
    clippy::missing_const_for_fn,
    clippy::unnecessary_wraps,
    reason = "not on every system"
)]
fn write_to_disk(directory: &Path) -> Result<()> {
    #[cfg(all(any(target_os = "linux", target_os = "android"), not(test)))]
    {
        let file = File::open(directory).map_err(io("open", directory))?;
        rustix::fs::syncfs(&file).map_err(|error| io("write", directory)(error.into()))?;
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android", test))))]
    rustix::fs::sync();
    let _ = directory;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CURRENT, KEPT, NEW, Repaired, STATE, Swap};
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
                let swap = Swap::new(&project, "mark", &step);
                let install = || {
                    make_new(&directory, &swap)?;
                    if scripts {
                        // As far as an install with scripts comes before they end.
                        swap.place(keep, true)
                    } else {
                        swap.finish(keep)
                    }
                };
                first_ended = install().is_ok();
                let left = Cell::new(second);
                let step = |_: &str| limited(&left);
                let second_ended = Swap::new(&project, "mark", &step).repair().is_ok();
                if !second_ended {
                    Swap::new(&project, "mark", &|_| Ok(())).repair().unwrap();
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
                let again = Swap::new(&project, "mark", &|_| Ok(())).repair();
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
            let error = Swap::new(&directory.path(""), "mark", &|_| Ok(()))
                .repair()
                .unwrap_err();
            assert!(error.to_string().contains("delete the one you do not need"));
            assert_eq!(tree(&directory.path("")), before);
        }
        let directory = Directory::new();
        directory.write(&[(".node_modules.bmux-old/a/x", "")]);
        let repaired = Swap::new(&directory.path(""), "mark", &|_| Ok(())).repair();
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
            r#"{"mark":"mark","scripts_due":false,"more":1}"#,
        )]);
        let error = Swap::new(&directory.path(""), "mark", &|_| Ok(()))
            .repair()
            .unwrap_err();
        assert!(error.to_string().contains("another version"));
    }

    /// What somebody who makes a project can put at one of our names.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Put {
        Nothing,
        Directory(Option<&'static str>),
        /// Its state leads to one in the home.
        StateLink,
        Link(&'static str),
        File,
    }

    #[cfg(unix)]
    fn put(directory: &Directory, name: &str, what: Put) {
        use std::os::unix::fs::symlink;
        let path = directory.path(name);
        match what {
            Put::Nothing => {}
            Put::Directory(state) => {
                let own = format!("{name}/from-{}", name.replace('/', "-"));
                let hidden = format!("{name}/.hidden/x");
                directory.write(&[(&own, ""), (&hidden, "")]);
                // Links in them are moved and deleted as links.
                symlink("../../home", path.join(".ssh-link")).unwrap();
                symlink("../../home", path.join("link")).unwrap();
                if let Some(state) = state {
                    directory.write(&[(&format!("{name}/{STATE}"), state)]);
                }
            }
            Put::StateLink => {
                directory.write(&[(&format!("{name}/x"), "")]);
                symlink("../../home/state", path.join(STATE)).unwrap();
            }
            Put::Link(to) => symlink(to, path).unwrap(),
            Put::File => directory.write(&[(name, "x")]),
        }
    }

    /// Every combination of what a project can bring, for a person without and with an install that
    /// broke off here.
    #[cfg(unix)]
    #[test]
    fn nothing_outside_is_touched_whatever_a_project_brings() {
        const DONE: &str = r#"{"mark":"mark","scripts_due":false,"keep_old":false}"#;
        const KEEP: &str = r#"{"mark":"mark","scripts_due":false,"keep_old":true}"#;
        const DUE: &str = r#"{"mark":"mark","scripts_due":true,"keep_old":false}"#;
        const OTHER: &str = r#"{"mark":"","scripts_due":false,"keep_old":false}"#;
        let puts = [
            Put::Nothing,
            Put::Directory(None),
            Put::Directory(Some(DONE)),
            Put::Directory(Some(KEEP)),
            Put::Directory(Some(DUE)),
            Put::Directory(Some(OTHER)),
            Put::StateLink,
            Put::Link("../home"),
            Put::Link("nowhere"),
            Put::File,
        ];
        let is_bad = |put: Put| matches!(put, Put::StateLink | Put::Link(_) | Put::File);
        let directory = Directory::new();
        directory.write(&[
            ("home/.ssh/key", ""),
            ("home/.config/x", ""),
            ("home/state", DONE),
            ("home/.bmux-install", DONE),
            ("home/package/x", ""),
        ]);
        let outside = tree(&directory.path("home"));
        let project = directory.path("p");
        for (current, new, old) in puts
            .iter()
            .flat_map(|a| puts.iter().map(move |b| (*a, *b)))
            .flat_map(|(a, b)| puts.iter().map(move |c| (a, b, *c)))
        {
            for mark in ["", "mark"] {
                std::fs::create_dir(&project).unwrap();
                put(&directory, "p/node_modules", current);
                put(&directory, "p/.node_modules.bmux-new", new);
                put(&directory, "p/.node_modules.bmux-old", old);
                let what = format!("{mark} {current:?} {new:?} {old:?}");
                let before = tree(&project);
                let result = Swap::new(&project, mark, &|_| Ok(())).repair();
                assert_eq!(tree(&directory.path("home")), outside, "{what}");
                let after = tree(&project);
                if result.is_err() || result == Ok(Repaired::Nothing) && mark.is_empty() {
                    assert_eq!(after, before, "{what}");
                }
                let has_bad = is_bad(current) || is_bad(new) || is_bad(old);
                let is_other = |put| put == Put::Directory(Some(OTHER));
                if has_bad || is_other(current) || is_other(new) {
                    assert!(result.is_err(), "{what}");
                }
                // Without an install that broke off, nothing here is ours.
                let has_ours = new != Put::Nothing
                    || old != Put::Nothing
                    || matches!(current, Put::Directory(Some(_)));
                if mark.is_empty() && has_ours {
                    assert!(result.is_err(), "{what}");
                }
                std::fs::remove_dir_all(&project).unwrap();
            }
        }
    }
}
