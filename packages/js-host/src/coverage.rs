//! `NODE_V8_COVERAGE`: files in a directory that tell how often each part of a program ran, in the
//! form of V8, for tools as `c8`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js::Runtime;
use bmux_js::coverage::ScriptCoverage;
use bmux_js_resolve::path_to_url;

use crate::host::{Host, State, Stop};
use crate::source_maps::Found;
use crate::system::Stream;
use crate::watching::quoted;

/// The variable that names the directory.
pub const VARIABLE: &str = "NODE_V8_COVERAGE";

/// The directory that `env` names, for [`crate::HostOptions::coverage`]. It is made absolute in
/// there, too: programs that this one starts may do so from another one.
pub fn coverage_directory(env: &mut [(String, String)], current: &Path) -> Option<PathBuf> {
    let (_, value) = env.iter_mut().find(|(name, _)| is_variable(name))?;
    if value.is_empty() {
        return None;
    }
    let directory = current.join(&value);
    *value = directory.to_string_lossy().into_owned();
    Some(directory)
}

/// Whether a variable is the one that names the directory.
#[must_use]
pub fn is_variable(name: &str) -> bool {
    name == VARIABLE || cfg!(windows) && name.eq_ignore_ascii_case(VARIABLE)
}

/// Where the counts of a thread go.
#[derive(Default)]
pub struct Counting {
    /// Nowhere without one, or once a script said so.
    directory: Cell<Option<PathBuf>>,
    /// The engine counts, whether or not it goes anywhere.
    counts: Cell<bool>,
    /// The time in the name of its last file.
    last: Cell<u128>,
    /// The name of the script that is compiled next, if the host wrote it in place of a file.
    ours: Rc<RefCell<Option<String>>>,
    /// Nothing is counted that is compiled now.
    is_paused: Rc<Cell<bool>>,
    /// The scripts whose files start with a byte order mark that counts, as it does in Node for
    /// those that `require` runs.
    marked: RefCell<BTreeSet<String>>,
}

impl Counting {
    /// Has `rt` count what is in files, if there is a directory for it.
    pub fn new(rt: &mut Runtime, directory: Option<PathBuf>) -> Self {
        let own = Self::default();
        if let Some(directory) = directory {
            own.start(rt, directory);
        }
        own
    }

    /// Has `rt` count from now on what is in files, of the scripts that it did not compile yet.
    pub fn start(&self, rt: &mut Runtime, directory: PathBuf) {
        self.count(rt);
        self.directory.set(Some(directory));
    }

    fn count(&self, rt: &mut Runtime) {
        if self.counts.replace(true) {
            rt.reset_coverage();
        } else {
            let (ours, is_paused) = (Rc::clone(&self.ours), Rc::clone(&self.is_paused));
            rt.count_coverage(move |name| {
                let is_left_out = is_paused.get() || ours.borrow().as_deref() == Some(name);
                !is_left_out && url_of(name).is_some()
            });
        }
    }

    pub fn directory(&self) -> Option<PathBuf> {
        let directory = self.directory.take();
        self.directory.set(directory.clone());
        directory
    }

    /// Leaves out what is compiled from now on, or no more.
    pub fn pause(&self, is_paused: bool) {
        self.is_paused.set(is_paused);
    }

    /// Notes what is compiled next, and whether the host wrote it.
    pub fn compiles(&self, name: &str, is_ours: bool) {
        *self.ours.borrow_mut() = is_ours.then(|| name.to_string());
    }

    /// Notes whether the byte order mark of the script `name` counts.
    pub fn marks(&self, name: &str, has_mark: bool) {
        if has_mark {
            self.marked.borrow_mut().insert(name.to_string());
        }
    }

    /// What is compiled now is counted for a file.
    pub fn is_on(&self) -> bool {
        self.counts.get() && !self.is_paused.get() && self.directory().is_some()
    }

    /// Writes no more.
    pub fn stop(&self) {
        self.directory.take();
    }
}

/// The URL of a script that is in a file.
pub fn url_of(name: &str) -> Option<String> {
    if name.starts_with("file:") {
        return Some(name.to_string());
    }
    let path = Path::new(name);
    let url = path.is_absolute().then(|| path_to_url(path))??;
    Some(url.into_string())
}

impl State {
    /// What ran since the last time.
    fn counted(&self, rt: &mut Runtime) -> Vec<ScriptCoverage> {
        let mut scripts = rt.coverage();
        rt.reset_coverage();
        let marked = self.counting.marked.borrow();
        for script in &mut scripts {
            if marked.contains(&*script.name) {
                add_mark(script);
            }
        }
        drop(marked);
        scripts
    }

    /// Counts from now on, for a script that takes the counts itself. What ran before is written,
    /// if it has to.
    pub fn start_counts(&self, rt: &mut Runtime) {
        self.write_coverage(rt);
        self.counting.count(rt);
    }

    /// What ran since the last time, for the script. Files have it too, if there are any: who
    /// reads them adds them up.
    pub fn take_counts(&self, rt: &mut Runtime) -> String {
        let scripts = self.counted(rt);
        self.write_counts(&scripts);
        report(&scripts, &[], self.machine.elapsed().as_secs_f64())
    }

    /// Writes the counts since the last time, if there is a directory for them.
    pub fn write_coverage(&self, rt: &mut Runtime) {
        if self.counting.directory().is_some() {
            let scripts = self.counted(rt);
            self.write_counts(&scripts);
        }
    }

    fn write_counts(&self, scripts: &[ScriptCoverage]) {
        let Some(directory) = self.counting.directory.take() else {
            return;
        };
        // Files are not to replace each other.
        let time = Duration::try_from_secs_f64(self.machine.wall_ms() / 1000.0);
        let time = time.unwrap_or_default().as_millis();
        let time = time.max(self.counting.last.get() + 1);
        self.counting.last.set(time);
        let worker = self.threads.worker.as_ref();
        let name = format!(
            "coverage-{}-{time}-{}.json",
            std::process::id(),
            worker.map_or(0, |worker| worker.id)
        );
        let maps = self.source_maps_by_url();
        let text = report(scripts, &maps, self.machine.elapsed().as_secs_f64());
        let written = self
            .machine
            .write_whole(&directory.join(name), text.as_bytes());
        if let Err(why) = written {
            let line = format!("Cannot write the coverage: {why}\n");
            let _ = self.machine.write(Stream::Err, line.as_bytes());
        }
        self.counting.directory.set(Some(directory));
    }
}

/// Counts the byte order mark of a script, which is before all but itself.
fn add_mark(script: &mut ScriptCoverage) {
    for (number, function) in script.functions.iter_mut().enumerate() {
        for (at, range) in function.ranges.iter_mut().enumerate() {
            range.start += u32::from((number, at) != (0, 0));
            range.end += 1;
        }
    }
}

/// What a file says.
fn report(scripts: &[ScriptCoverage], maps: &[(String, Rc<Found>)], time: f64) -> String {
    let mut out = String::from("{\"result\":[");
    let mut is_first = true;
    for (number, script) in scripts.iter().enumerate() {
        // (An empty file has nothing to tell, not even that it ran.)
        let url = url_of(&script.name).filter(|_| !script.functions.is_empty());
        let Some(url) = url else {
            continue;
        };
        if !std::mem::take(&mut is_first) {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"scriptId\":\"{}\",\"url\":{},\"functions\":[",
            number + 1,
            quoted(&url)
        );
        for (at, function) in script.functions.iter().enumerate() {
            let _ = write!(
                out,
                "{}{{\"functionName\":{},\"ranges\":[",
                if at == 0 { "" } else { "," },
                quoted(&function.name)
            );
            for (at, range) in function.ranges.iter().enumerate() {
                let _ = write!(
                    out,
                    "{}{{\"startOffset\":{},\"endOffset\":{},\"count\":{}}}",
                    if at == 0 { "" } else { "," },
                    range.start,
                    range.end,
                    range.count
                );
            }
            // As V8 has it: of one that never ran, nobody looked at the parts, but that for the
            // fields of a class is compiled with it.
            let ran = function.ranges.iter().any(|range| range.count > 0)
                || function.name == "<instance_members_initializer>";
            let _ = write!(out, "],\"isBlockCoverage\":{ran}}}");
        }
        out.push_str("]}");
    }
    let _ = write!(out, "],\"timestamp\":{time}");
    for (at, (url, found)) in maps.iter().enumerate() {
        out.push_str(if at == 0 {
            ",\"source-map-cache\":{"
        } else {
            ","
        });
        let _ = write!(
            out,
            "{}:{{\"lineLengths\":{:?},\"data\":{},\"url\":null}}",
            quoted(url),
            found.lengths,
            found.json
        );
    }
    out.push_str(if maps.is_empty() { "}" } else { "}}" });
    out
}

impl Host {
    /// Looks whether the script may write the files of its coverage, if it has to, and read them,
    /// if it `reads` them.
    ///
    /// # Errors
    ///
    /// * It may not, which its end would be late to say.
    pub fn check_coverage(&self, reads: bool) -> Result<(), Stop> {
        let counting = &self.state.counting;
        let Some(directory) = counting.directory.take() else {
            return Ok(());
        };
        let machine = &self.state.machine;
        if let Err(why) = machine.may_write(&directory.join("coverage.json")) {
            let text = format!("{VARIABLE}: the coverage cannot be written. {why}");
            return Err(Stop::Error(text));
        }
        if reads && let Err(why) = machine.kind(&directory) {
            let text = format!("{VARIABLE}: the coverage cannot be read. {why}");
            return Err(Stop::Error(text));
        }
        counting.directory.set(Some(directory));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bmux_js::coverage::{FunctionCoverage, Range};

    use super::*;

    #[test]
    fn a_directory_becomes_absolute_for_other_programs() {
        let env = |value: &str| vec![(VARIABLE.to_string(), value.to_string())];
        let current = std::env::temp_dir();
        let mut given = env("a");
        let directory = coverage_directory(&mut given, &current);
        assert_eq!(directory, Some(current.join("a")));
        assert_eq!(given[0].1, current.join("a").to_string_lossy());
        assert_eq!(coverage_directory(&mut env(""), &current), None);
        assert_eq!(coverage_directory(&mut [], &current), None);
    }

    #[test]
    fn a_report_is_json() {
        let range = |start, end, count| Range { start, end, count };
        let name = if cfg!(windows) {
            "C:\\a b.js"
        } else {
            "/a b.js"
        };
        let script = |name: &str| ScriptCoverage {
            name: name.into(),
            functions: vec![
                FunctionCoverage {
                    name: "\"a\"\n".to_string(),
                    ranges: vec![range(0, 9, 1), range(3, 4, 0)],
                },
                FunctionCoverage {
                    name: String::new(),
                    ranges: vec![range(5, 6, 0)],
                },
            ],
        };
        let text = report(
            &[script("node:x"), script(name), script("file:///b.mjs?q")],
            &[],
            1.5,
        );
        let functions = r#"[{"functionName":"\"a\"\u000a","ranges":[{"startOffset":0,"endOffset":9,"count":1},{"startOffset":3,"endOffset":4,"count":0}],"isBlockCoverage":true},{"functionName":"","ranges":[{"startOffset":5,"endOffset":6,"count":0}],"isBlockCoverage":false}]"#;
        let place = if cfg!(windows) {
            "file:///C:/a%20b.js"
        } else {
            "file:///a%20b.js"
        };
        assert_eq!(
            text,
            format!(
                r#"{{"result":[{{"scriptId":"2","url":"{place}","functions":{functions}}},{{"scriptId":"3","url":"file:///b.mjs?q","functions":{functions}}}],"timestamp":1.5}}"#
            )
        );
    }
}
