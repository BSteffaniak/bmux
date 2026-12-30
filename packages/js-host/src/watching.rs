//! `node --watch`: runs a program again when a file changes that it is made of. What runs it is
//! JavaScript, in `builtins/internal/watch-mode.js`. The program itself tells which files that
//! are, over its channel, as soon as it reads one: it may never come to an end.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::Ordering;

use bmux_js::Value;
use bmux_js::host::Rooted;

use crate::host::{Host, State, Stop};
use crate::machine::Failure;
use crate::machine::children::Pipe;
use crate::machine::files::Stat;
use crate::machine::tasks::Task;
use crate::machine::threads::Letter;

/// By this variable a program knows that it has to tell of its files. Its value comes with each, by
/// which the other program knows them from what a script sends.
const VARIABLE: &str = "BMUX_JS_WATCHED";

/// The same for the programs of a script of `package.json` that is watched: the file that they add
/// to. It stays there for those that they start.
const FILE: &str = "BMUX_JS_WATCHED_IN";

/// The file in which this program is to tell which files it is made of, for
/// [`Host::tell_files_in`].
#[must_use]
pub fn inherited_watch_file(env: &[(String, String)]) -> Option<PathBuf> {
    let (_, path) = env.iter().find(|(name, _)| name == FILE)?;
    Some(PathBuf::from(path))
}

/// Takes out of `env` that this program is to tell which files it is made of: what
/// [`Host::tell_files`] needs for that.
pub fn inherited_watch(env: &mut Vec<(String, String)>) -> Option<String> {
    let at = env.iter().position(|(name, _)| name == VARIABLE)?;
    Some(env.remove(at).1)
}

/// The files of modules that were read, for the program that started this one.
#[derive(Default)]
pub struct Told {
    files: RefCell<BTreeSet<PathBuf>>,
    /// What writes to that program. The script may close it.
    to: RefCell<Weak<Pipe>>,
    /// Or where to write it otherwise.
    file: RefCell<Option<Box<dyn Write>>>,
    /// What comes with each.
    word: RefCell<String>,
}

impl Told {
    /// From now on, `pipe` leads to that program.
    pub fn go_to(&self, pipe: &Rc<Pipe>) {
        self.to.replace(Rc::downgrade(pipe));
    }
}

impl State {
    /// Reads a file that the program is made of.
    pub fn read_module(&self, path: &Path) -> Result<String, Failure> {
        if self.threads.group.is_watched.load(Ordering::Relaxed) {
            // Also one that cannot be read: it may be just being written.
            let found = self.machine.stat(path, false).map(Task::now);
            // One that this run may not read does not count.
            if let Ok(found) = found {
                self.tell_file(path, found.ok().map(|stat| stamp(&stat)));
            }
        }
        self.machine.read(path)
    }

    /// Tells of a file that the program is made of. With `stamp`, who hears of it sees whether it
    /// changed since then.
    pub fn tell_file(&self, path: &Path, stamp: Option<String>) {
        if !self.told.files.borrow_mut().insert(path.to_path_buf()) {
            return;
        }
        if let Some(worker) = &self.threads.worker {
            let letter = Letter::File(path.to_path_buf(), stamp);
            drop(worker.control.send(letter, None));
            return;
        }
        let pipe = self.told.to.borrow().upgrade();
        let mut file = self.told.file.borrow_mut();
        if pipe.is_some() || file.is_some() {
            // The first is as Node says it.
            let line = format!(
                "{{\"watch:require\":[{}],\"stamp\":\"{}\",\"word\":{}}}\n",
                quoted(&path.to_string_lossy()),
                stamp.unwrap_or_default(),
                quoted(&self.told.word.borrow())
            );
            if let Some(file) = &mut *file {
                // Then it is not watched.
                let _ = file.write_all(line.as_bytes());
            } else if let Some(pipe) = pipe {
                pipe.write_unheard(line.into_bytes());
            }
        }
    }
}

/// What differs once a file was written again: when that was, and its size.
fn stamp(stat: &Stat) -> String {
    let [_, (seconds, nanoseconds), ..] = stat.times;
    let [.., size, _] = stat.numbers;
    format!("{seconds}.{nanoseconds:09} {size}")
}

/// `text` as JSON.
pub fn quoted(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What `node --watch` runs, and when again.
#[allow(clippy::struct_excessive_bools)] // Each is a choice of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watch {
    /// The arguments for `node`, without those about watching.
    pub arguments: Vec<String>,
    /// How many of them are options.
    pub options: usize,
    /// The files and directories whose changes count. Without any, those are the files that the
    /// program is made of.
    pub paths: Vec<String>,
    /// Others that count: those with variables.
    pub files: Vec<String>,
    /// The name of the signal that ends the program (`SIGTERM`).
    pub signal: Option<String>,
    /// A terminal is not cleared before the program runs again.
    pub keeps_output: bool,
    /// What a script itself says of files does not count, as this program may see more than it.
    pub trusts_no_script: bool,
    /// The arguments run a script of `package.json`: the programs in it tell of their files
    /// ([`inherited_watch_file`]), and all of them end before it runs again.
    pub is_package_script: bool,
}

impl Host {
    /// Has the program tell the one that started it, over the channel, which files it is made of.
    /// The channel has to be there ([`Host::connect`]). `word` is from [`inherited_watch`].
    pub fn tell_files(&mut self, word: String) {
        self.state.told.word.replace(word);
        let is_watched = &self.state.threads.group.is_watched;
        is_watched.store(true, Ordering::Relaxed);
        // Which opens the channel.
        let process = self.process.clone();
        let _ = self.guarded(|rt, _| {
            let key = rt.key("channel");
            rt.get_v(&process.value(), key)?;
            Ok(())
        });
    }

    /// The same for a program somewhere in a script that is watched: it writes that to `file`
    /// (the one of [`inherited_watch_file`]), at its end.
    pub fn tell_files_in(&mut self, file: impl Write + 'static) {
        self.state.told.file.replace(Some(Box::new(file)));
        let is_watched = &self.state.threads.group.is_watched;
        is_watched.store(true, Ordering::Relaxed);
    }

    /// Runs a program, and again whenever a file changes that counts, until somebody ends this
    /// one.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn watch(&mut self, watch: &Watch) -> Result<(), Stop> {
        let started = self.guarded(|rt, state| {
            let module = state.builtin(rt, "internal/watch-mode")?;
            let key = rt.key("command");
            let command = rt.get_v(&module, key)?;
            let roots = rt.root_table();
            let command = roots.root(command);
            let lists = [&watch.arguments, &watch.paths, &watch.files].map(|all| {
                let all = all.iter().map(|one| rt.string_value(one)).collect();
                roots.root(Value::Object(rt.new_array(all)))
            });
            let signal = watch.signal.as_deref();
            let signal = signal.map_or(Value::Undefined, |name| rt.string_value(name));
            let mut args: Vec<_> = lists.iter().map(Rooted::value).collect();
            #[allow(clippy::cast_precision_loss)] // There are not that many arguments.
            args.push(Value::Number(watch.options as f64));
            let trusts = !watch.trusts_no_script;
            args.extend([watch.keeps_output, trusts, watch.is_package_script].map(Value::Bool));
            args.push(signal);
            rt.call_function(&command.value(), &Value::Undefined, &args)?;
            Ok(())
        });
        match started {
            Ok(()) | Err(Stop::Handled) => self.run_event_loop(),
            Err(stop) => Err(stop),
        }
    }
}
