//! What scripts start to run other scripts: `process.execPath`.

use std::cell::OnceCell;
use std::fmt;
use std::rc::Rc;

/// How a program runs scripts that does something else by its own name.
///
/// Scripts expect of `process.execPath` that it runs the script that is its first argument.
#[derive(Clone)]
pub struct Runner {
    find: Rc<dyn Fn() -> Option<String>>,
    command: &'static str,
}

impl Runner {
    /// `find` gives the path under which the program runs scripts, or none if there is no such.
    /// It is called at most once, when a script first asks. `command` is what the program needs
    /// as its first argument by its own name.
    #[must_use]
    pub fn new(command: &'static str, find: impl Fn() -> Option<String> + 'static) -> Self {
        Self {
            find: Rc::new(find),
            command,
        }
    }
}

impl fmt::Debug for Runner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runner")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// This program, as scripts know it.
pub struct Program {
    own: String,
    runner: Option<Runner>,
    found: OnceCell<Option<String>>,
}

impl Program {
    pub const fn new(own: String, runner: Option<Runner>) -> Self {
        Self {
            own,
            runner,
            found: OnceCell::new(),
        }
    }

    /// Whether its path is only found when a script asks.
    pub const fn is_found_later(&self) -> bool {
        self.runner.is_some()
    }

    fn found(&self) -> Option<&str> {
        let find = || self.runner.as_ref().and_then(|runner| (runner.find)());
        self.found.get_or_init(find).as_deref()
    }

    /// `process.execPath`.
    pub fn path(&self) -> &str {
        self.found().unwrap_or(&self.own)
    }

    /// Whether `file` is this program, by either of its names.
    pub fn is_own(&self, file: &str) -> bool {
        file == self.own || file == self.path()
    }

    /// What has to be the first argument if `file` is started to run a script: something only if
    /// the program has no other path for that.
    pub fn command_of(&self, file: &str) -> Option<&'static str> {
        let runner = self.runner.as_ref().filter(|_| file == self.own)?;
        self.found().is_none().then_some(runner.command)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn it_is_looked_for_once_and_only_when_asked() {
        let count = Rc::new(Cell::new(0));
        let program = |found: Option<&'static str>| {
            let count = Rc::clone(&count);
            let runner = Runner::new("run", move || {
                count.set(count.get() + 1);
                found.map(str::to_string)
            });
            Program::new("/bin/own".to_string(), Some(runner))
        };
        let linked = program(Some("/data/other"));
        assert_eq!(linked.command_of("/bin/true"), None);
        assert_eq!(count.get(), 0);
        assert_eq!(linked.path(), "/data/other");
        assert!(linked.is_own("/data/other") && linked.is_own("/bin/own"));
        assert!(!linked.is_own("own") && !linked.is_own("/bin/true"));
        // Who starts it by its own name means that.
        assert_eq!(linked.command_of("/bin/own"), None);
        assert_eq!(count.get(), 1);

        let missing = program(None);
        assert_eq!(missing.path(), "/bin/own");
        assert_eq!(missing.command_of("/bin/own"), Some("run"));
        assert_eq!(missing.command_of("own"), None);
        assert_eq!(count.get(), 2);

        let plain = Program::new("/bin/own".to_string(), None);
        assert!(!plain.is_found_later());
        assert_eq!(
            (plain.path(), plain.command_of("/bin/own")),
            ("/bin/own", None)
        );
    }
}
