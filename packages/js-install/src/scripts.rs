//! Install scripts of the packages that the person allows, and of no others.
//!
//! The project writes the lock file, so it could put other code under an approved name, or in the
//! folder of a package that the script loads. So the approved package and everything that its own
//! `package.json` leads to has to come from the registry of the person's `~/.npmrc`, or npm's, at
//! the address of its name and version ([`vouch`]).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, Result, io, wrong};
use crate::lock::{Lock, Package};
use crate::names::is_package;
use crate::npmrc::{Environment, Npmrc};
use crate::plan::{Archive, Plan, depth};
use crate::process::{self, End, Script};
use crate::swap::{Step, is_there};
use crate::vouch::Tree;
use crate::{Around, below, bins};

/// In `node_modules` while scripts run: the commands of the package whose script it is, and of
/// those it depends on. `PATH` begins with it. npm has every `.bin` around it there; then any
/// package with a command called `node` would run on another one's approval.
const COMMANDS: &str = ".bmux-commands";
const EVENTS: [&str; 3] = ["preinstall", "install", "postinstall"];
const GYP: &str = "node-gyp rebuild";

/// A package whose install scripts may run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    name: String,
    version: Option<String>,
}

impl Approval {
    /// From `NAME` or `NAME@VERSION`.
    ///
    /// # Errors
    ///
    /// * It is neither.
    pub fn parse(text: &str) -> Result<Self> {
        let at = text.rfind('@').filter(|at| *at > 0);
        let (name, version) = at.map_or((text, None), |at| (&text[..at], Some(&text[at + 1..])));
        if !is_package(name) || version.is_some_and(|version| !is_version(version)) {
            return wrong(format!("'{text}' is no NAME or NAME@VERSION of a package"));
        }
        Ok(Self {
            name: name.to_string(),
            version: version.map(str::to_string),
        })
    }

    /// Whether it is for one version only.
    #[must_use]
    pub const fn has_version(&self) -> bool {
        self.version.is_some()
    }

    fn covers(&self, name: &str, version: Option<&str>) -> bool {
        self.name == name && (self.version.is_none() || self.version.as_deref() == version)
    }
}

/// Whether it is one version, not a range, and has nothing that means something in an address.
pub fn is_version(version: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b".+-".contains(&b);
    let numbers: Vec<&str> = version.splitn(3, '.').collect();
    numbers.len() == 3
        && numbers
            .iter()
            .all(|number| number.starts_with(|c: char| c.is_ascii_digit()))
        && version.bytes().all(plain)
}

/// The archives (by number) whose scripts may run. What `now` names has to be there in one version;
/// `always` is for all projects.
pub fn approved(plan: &Plan, now: &[Approval], always: &[Approval]) -> Result<BTreeSet<usize>> {
    let of = |approval: &Approval| {
        let archives = plan.archives.iter().enumerate();
        archives
            .filter(|(_, archive)| approval.covers(&archive.name, archive.version.as_deref()))
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    };
    let mut all: BTreeSet<usize> = always.iter().flat_map(of).collect();
    for approval in now {
        let found = of(approval);
        let name = &approval.name;
        let labels = found.iter().map(|i| plan.archives[*i].label.as_str());
        let labels: Vec<&str> = labels.collect::<BTreeSet<_>>().into_iter().collect();
        if labels.is_empty() {
            let version = approval.version.as_ref();
            let version = version.map_or_else(String::new, |version| format!("@{version}"));
            return wrong(format!(
                "--allow-scripts={name}{version}: this project installs no such package, or not \
                 from an archive of its own"
            ));
        }
        if labels.len() > 1 {
            return wrong(format!(
                "--allow-scripts={name}: there are {}. Say which",
                labels.join(" and ")
            ));
        }
        all.extend(found);
    }
    Ok(all)
}

/// Those of `with_scripts` (`NAME@VERSION`) for which the project's `package.json` asks.
pub fn suggested(asked: &Package, with_scripts: &[String]) -> Vec<String> {
    let Some(Value::Object(entries)) = &asked.allow_scripts else {
        return Vec::new();
    };
    let wanted = entries
        .iter()
        .filter(|(_, value)| **value == Value::Bool(true));
    let wanted: Vec<Approval> = wanted
        .filter_map(|(text, _)| Approval::parse(text).ok())
        .collect();
    let is_wanted = |label: &&String| {
        let (name, version) = label.rsplit_once('@').unwrap_or((label, ""));
        wanted.iter().any(|w| w.covers(name, Some(version)))
    };
    with_scripts.iter().filter(is_wanted).cloned().collect()
}

/// The scripts that npm would run for the package in `folder`, by event.
pub fn of(folder: &Path, package: &Value) -> Vec<(&'static str, String)> {
    let script = |event: &str| {
        let script = package["scripts"][event].as_str();
        script.filter(|script| !script.trim().is_empty())
    };
    let is_gyp = script("preinstall").is_none()
        && script("install").is_none()
        && package["gypfile"] != Value::Bool(false)
        && folder.join("binding.gyp").is_file();
    let events = EVENTS.iter().filter_map(|event| {
        let gyp = (is_gyp && *event == "install").then_some(GYP);
        Some((*event, script(event).or(gyp)?.to_string()))
    });
    events.collect()
}

/// The `package.json` in `folder`; nothing if there is none that can be read.
pub fn read_package(folder: &Path) -> Value {
    let text = fs::read_to_string(folder.join("package.json")).unwrap_or_default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).unwrap_or_default()
}

/// A package with scripts to run.
#[derive(Debug)]
pub struct Due {
    archive: usize,
    pub folder: String,
    pub label: String,
    scripts: Vec<(&'static str, String)>,
    package: Value,
    /// The folders of what its `package.json` names.
    direct: Vec<String>,
}

/// The packages of `approved` that have scripts, in npm's order, and the archives that a script may
/// load. `new` holds all packages.
///
/// # Errors
///
/// * Something that a script may load does not come from where its name and version belong.
pub fn due(tree: &Tree<'_>, approved: &BTreeSet<usize>) -> Result<(Vec<Due>, BTreeSet<usize>)> {
    let mut all = Vec::new();
    let mut vouched = BTreeSet::new();
    for i in approved {
        let archive = &tree.plan.archives[*i];
        let folder = below(tree.new, &archive.folder);
        let package = read_package(&folder);
        let scripts = of(&folder, &package);
        if scripts.is_empty() {
            continue;
        }
        let direct = tree.vouch(archive, &mut vouched)?;
        all.push(Due {
            archive: *i,
            folder: archive.folder.clone(),
            label: archive.label.clone(),
            scripts,
            package,
            direct,
        });
    }
    all.sort_by(|a, b| (depth(&a.folder), &a.folder).cmp(&(depth(&b.folder), &b.folder)));
    Ok((all, vouched))
}

/// Node, and what builds packages with C++ code, from the person's `PATH`.
#[derive(Debug)]
pub struct Tools {
    path: Vec<PathBuf>,
    node: PathBuf,
    /// The file of node-gyp that Node runs, if it was found.
    gyp: Option<PathBuf>,
    /// `node-gyp` is in `PATH` itself.
    has_gyp: bool,
}

impl Tools {
    /// Finds them for `due`. What is in the `project`, or in the commands of some `node_modules`,
    /// does not count: a shell that was started by a script of `package.json` has these in `PATH`.
    ///
    /// # Errors
    ///
    /// * One that is needed is not there, or `PATH` cannot hold the project's own.
    pub fn find(environment: &Environment, project: &Path, due: &[Due]) -> Result<Self> {
        if std::env::join_paths([project]).is_err() {
            return wrong(format!(
                "{} has a character that no directory in PATH may have, so install scripts cannot \
                 run in it. Nothing was changed",
                project.display()
            ));
        }
        let variables = environment.iter().filter(|(name, _)| is_path(name));
        let path: Vec<PathBuf> = variables
            .flat_map(|(_, path)| std::env::split_paths(path))
            .filter(|directory| is_the_persons(directory, Some(project)))
            .collect();
        let find = |names: &[&str]| {
            path.iter()
                .flat_map(|directory| names.iter().map(|name| directory.join(name)))
                .find(|file| is_program(file))
        };
        let gyps: &[&str] = if cfg!(windows) {
            &["node-gyp.cmd", "node-gyp.exe"]
        } else {
            &["node-gyp"]
        };
        let labels = |due: Vec<&Due>| {
            let labels: Vec<&str> = due.iter().map(|due| due.label.as_str()).collect();
            labels.join(", ")
        };
        let Some(node) = find(&[NODE]) else {
            return wrong(format!(
                "The install scripts of {} need Node.js, and there is no `node` in PATH. Nothing \
                 was changed. Install Node.js, or do without the scripts: --ignore-scripts",
                labels(due.iter().collect())
            ));
        };
        let in_path = find(gyps);
        let has_gyp = in_path.is_some();
        let is_script = |file: &PathBuf| file.extension().is_some_and(|ending| ending == "js");
        let in_path = in_path.and_then(|file| fs::canonicalize(file).ok());
        let gyp = in_path.filter(is_script).or_else(|| gyp_of(&node));
        if gyp.is_none() && !has_gyp {
            let needs = |due: &&Due| due.scripts.iter().any(|(_, script)| script == GYP);
            let needing = labels(due.iter().filter(needs).collect());
            if !needing.is_empty() {
                return wrong(format!(
                    "{needing} has to be built with node-gyp, which is neither in PATH nor beside \
                     Node.js. Nothing was changed. Install it, or do without: --ignore-scripts"
                ));
            }
        }
        Ok(Self {
            path,
            node,
            gyp,
            has_gyp,
        })
    }
}

/// The file of Node in a directory of `PATH`.
const NODE: &str = if cfg!(windows) { "node.exe" } else { "node" };

/// Whether a directory of `PATH` is one that the person put there: it is not in the `project`, nor
/// has it the commands of packages.
fn is_the_persons(directory: &Path, project: Option<&Path>) -> bool {
    let is_in_project = |real: &Path| project.is_some_and(|project| real.starts_with(project));
    directory.is_absolute()
        && !directory.ends_with("node_modules/.bin")
        && fs::canonicalize(directory).is_ok_and(|real| !is_in_project(&real))
}

/// The person's Node in the directories of `path`; not one that is part of the `project`.
#[must_use]
pub fn installed_node(path: &OsStr, project: Option<&Path>) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|directory| is_the_persons(directory, project))
        .map(|directory| directory.join(NODE))
        .find(|file| is_program(file))
}

/// The node-gyp in the npm that came with `node`.
fn gyp_of(node: &Path) -> Option<PathBuf> {
    let node = fs::canonicalize(node).ok()?;
    let directory = node.parent()?;
    ["../lib/node_modules", "node_modules"]
        .iter()
        .map(|modules| directory.join(modules))
        .map(|modules| modules.join("npm/node_modules/node-gyp/bin/node-gyp.js"))
        .find_map(|file| fs::canonicalize(file).ok())
}

fn is_program(file: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.metadata()
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    file.is_file()
}

pub const fn is_path(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case("PATH")
    } else {
        matches!(name.as_bytes(), b"PATH")
    }
}

/// What the scripts of one install need.
pub struct Run<'a> {
    /// The `node_modules` that is in its place.
    pub current: &'a Path,
    pub lock: &'a Lock,
    pub plan: &'a Plan,
    pub npmrc: &'a Npmrc,
    pub tools: &'a Tools,
    pub around: &'a Around,
    /// Held by each script.
    pub journal: &'a File,
    pub step: Step<'a>,
}

/// A package that could not be installed but is optional: where it was, and what to say of it.
#[derive(Debug, PartialEq, Eq)]
pub struct Removed {
    pub folder: String,
    pub why: String,
}

impl Run<'_> {
    /// Runs all scripts, one at a time, each event for all packages.
    ///
    /// # Errors
    ///
    /// * The outer one: it broke off, as if the process had ended.
    /// * The inner one: a script failed or was interrupted, and the install does not count.
    pub fn all(&self, due: &[Due]) -> Result<Result<Vec<Removed>>> {
        let mut removed: Vec<Removed> = Vec::new();
        for event in EVENTS {
            for package in due {
                let is_gone = |gone: &Removed| {
                    let rest = package.folder.strip_prefix(&gone.folder);
                    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                };
                let script = package.scripts.iter().find(|(name, _)| *name == event);
                let Some((_, script)) = script.filter(|_| !removed.iter().any(is_gone)) else {
                    continue;
                };
                (self.step)(&format!("run {event} of {}", package.label))?;
                match self.one(package, event, script) {
                    Ok(None) => {}
                    Ok(Some(why)) => removed.push(Removed {
                        folder: package.folder.clone(),
                        why,
                    }),
                    Err(error) => return Ok(Err(error)),
                }
            }
        }
        Ok(self.remove_commands().map(|()| removed))
    }

    /// Runs one script. Returns why an optional package had to be removed.
    fn one(&self, due: &Due, event: &str, script: &str) -> Result<Option<String>> {
        if self
            .around
            .interrupted
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Error::Interrupted);
        }
        let folder = below(self.current, &due.folder);
        let commands = self.make_commands(due)?;
        let environment = self.environment(due, &folder, &commands, event, script)?;
        (self.around.say)(&due.label, &format!("> {event}: {script}"));
        let run = Script {
            label: &due.label,
            command: OsStr::new(script),
            directory: &folder,
            environment: &environment,
        };
        let (interrupted, say) = (&self.around.interrupted, &self.around.say);
        let why = match process::run(&run, self.journal, interrupted, say) {
            End::Well => return Ok(None),
            End::Interrupted => return Err(Error::Interrupted),
            End::Badly(why) => format!("The {event} script of {} {why}", due.label),
        };
        if !self.lock.packages[&due.folder].optional {
            return wrong(format!(
                "{why}. node_modules is as it was before; what scripts did elsewhere stays"
            ));
        }
        self.remove(due, &folder)?;
        Ok(Some(why))
    }

    fn remove(&self, due: &Due, folder: &Path) -> Result<()> {
        if is_there(folder)? {
            fs::remove_dir_all(folder).map_err(io("delete", folder))?;
        }
        let start = due.folder.rfind("node_modules/").unwrap_or(0) + "node_modules/".len();
        let (around, name) = due.folder.split_at(start);
        let bin = self.lock.packages[&due.folder].bin.as_ref();
        for command in bins::commands(name, bin) {
            bins::unlink(&below(self.current, around), &command, name)?;
        }
        Ok(())
    }

    /// Makes the directory with the commands that the scripts of `due` may use.
    fn make_commands(&self, due: &Due) -> Result<PathBuf> {
        self.remove_commands()?;
        let directory = self.current.join(COMMANDS);
        fs::create_dir(&directory).map_err(io("create", &directory))?;
        for path in std::iter::once(&due.folder).chain(&due.direct) {
            let folder = below(self.current, path);
            let package = read_package(&folder);
            let in_folder = path.rsplit("node_modules/").next().unwrap_or(path);
            let name = package["name"].as_str().unwrap_or(in_folder);
            let from = path.strip_prefix("node_modules/").unwrap_or(path);
            for command in bins::commands(name, package.get("bin")) {
                bins::start(&directory, &command, &folder, &format!("../{from}"), None)?;
            }
        }
        if self.tools.gyp.is_some() && !self.tools.has_gyp {
            let (name, text) = if cfg!(windows) {
                ("node-gyp.cmd", "@node \"%npm_config_node_gyp%\" %*\r\n")
            } else {
                (
                    "node-gyp",
                    "#!/bin/sh\nexec node \"$npm_config_node_gyp\" \"$@\"\n",
                )
            };
            let file = directory.join(name);
            if !is_there(&file)? {
                fs::write(&file, text).map_err(io("write", &file))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mode = fs::Permissions::from_mode(0o755);
                    fs::set_permissions(&file, mode).map_err(io("change", &file))?;
                }
            }
        }
        Ok(directory)
    }

    fn remove_commands(&self) -> Result<()> {
        let directory = self.current.join(COMMANDS);
        if is_there(&directory)? {
            // Of a link only the link itself goes.
            fs::remove_dir_all(&directory).map_err(io("delete", &directory))?;
        }
        Ok(())
    }

    /// The person's environment without anything of npm's or that `~/.npmrc` takes a token from,
    /// and with what npm says of the package.
    fn environment(
        &self,
        due: &Due,
        folder: &Path,
        commands: &Path,
        event: &str,
        script: &str,
    ) -> Result<Environment> {
        let Self { npmrc, tools, .. } = self;
        let archive: &Archive = &self.plan.archives[due.archive];
        let entry = &self.lock.packages[&due.folder];
        let mut all = self.around.environment.clone();
        all.retain(|name, _| {
            let is_npms = name.to_ascii_lowercase().starts_with("npm_");
            !is_npms && !is_path(name) && !npmrc.is_secret(name)
        });
        let shown = |path: &Path| path.to_string_lossy().into_owned();
        let path = std::iter::once(commands).chain(tools.path.iter().map(PathBuf::as_path));
        let path = std::env::join_paths(path)
            .map_err(|error| Error::Message(format!("PATH cannot be set: {error}")))?;
        let project = self.current.parent().unwrap_or(self.current);
        let one = |is: bool| if is { "1" } else { "" }.to_string();
        let own = [
            ("PATH", path.to_string_lossy().into_owned()),
            ("INIT_CWD", shown(project)),
            ("NODE", shown(&tools.node)),
            ("npm_node_execpath", shown(&tools.node)),
            ("npm_lifecycle_event", event.to_string()),
            ("npm_lifecycle_script", script.to_string()),
            ("npm_package_json", shown(&folder.join("package.json"))),
            ("npm_package_resolved", archive.address.as_str().to_string()),
            (
                "npm_package_integrity",
                entry.integrity.clone().unwrap_or_default(),
            ),
            ("npm_package_optional", one(entry.optional)),
            ("npm_package_dev", one(entry.dev)),
            ("npm_package_peer", one(entry.peer)),
            (
                "npm_package_dev_optional",
                one(entry.dev_optional && !entry.dev && !entry.optional),
            ),
        ];
        all.extend(package_variables(&due.package));
        all.extend(own.map(|(name, value)| (name.to_string(), value)));
        if let Some(gyp) = &tools.gyp {
            all.insert("npm_config_node_gyp".to_string(), shown(gyp));
        }
        Ok(all)
    }
}

/// What npm tells scripts of the package they belong to.
pub fn package_variables(package: &Value) -> Vec<(String, String)> {
    let mut told = Vec::new();
    for field in ["name", "version", "config", "engines"] {
        if let Some(value) = package.get(field) {
            tell(field, value, &mut told);
        }
    }
    match package.get("bin") {
        Some(Value::String(file)) => {
            let name = package["name"].as_str().unwrap_or_default();
            let name = name.rsplit('/').next().unwrap_or(name);
            told.push((format!("bin_{name}"), file.clone()));
        }
        Some(bin) => tell("bin", bin, &mut told),
        None => {}
    }
    // No system can hold the others.
    told.retain(|(name, value)| !name.contains(['=', '\0']) && !value.contains('\0'));
    told.into_iter()
        .map(|(name, value)| (format!("npm_package_{name}"), value))
        .collect()
}

/// The variables for a value: those of objects and lists by their keys.
fn tell(name: &str, value: &Value, out: &mut Vec<(String, String)>) {
    let text = match value {
        Value::Null | Value::Bool(false) => String::new(),
        Value::Bool(true) => "true".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(values) => {
            for (i, value) in values.iter().enumerate() {
                tell(&format!("{name}_{i}"), value, out);
            }
            return;
        }
        Value::Object(values) => {
            for (key, value) in values {
                tell(&format!("{name}_{key}"), value, out);
            }
            return;
        }
    };
    out.push((name.to_string(), text));
}

#[cfg(test)]
mod tests {
    use super::{Approval, of, suggested, tell};
    use crate::testing::Directory;
    use serde_json::json;

    #[test]
    fn approvals_are_names_with_one_version() {
        let some = |name: &str, version: Option<&str>| {
            Ok(Approval {
                name: name.to_string(),
                version: version.map(str::to_string),
            })
        };
        assert_eq!(Approval::parse("esbuild"), some("esbuild", None));
        assert_eq!(Approval::parse("a@0.25.0"), some("a", Some("0.25.0")));
        assert_eq!(Approval::parse("@s/a"), some("@s/a", None));
        let beta = "1.0.0-beta.1+x";
        assert_eq!(
            Approval::parse(&format!("@s/a@{beta}")),
            some("@s/a", Some(beta))
        );
        for bad in [
            "",
            "@",
            "@s",
            "a@",
            "a@^1.0.0",
            "a@1",
            "a@1.0",
            "a@latest",
            "a@1.0.0/x",
            "../a",
            "a b",
            "*",
            "a@1.*.0",
            "a@1.0.x",
            "a,b",
            "a@1.0.0 || 2.0.0",
        ] {
            assert!(Approval::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_project_only_suggests() {
        let package =
            json!({"allowScripts": {"a": true, "@s/b@1.0.0": true, "c": false, "d@2.0.0": true}});
        let package = serde_json::from_value(package).unwrap();
        let all = ["a@3.0.0", "@s/b@1.0.0", "c@1.0.0", "d@1.0.0"].map(str::to_string);
        assert_eq!(suggested(&package, &all), ["a@3.0.0", "@s/b@1.0.0"]);
    }

    #[test]
    fn scripts_are_those_npm_runs() {
        let directory = Directory::new();
        let names = |package| {
            let scripts = of(&directory.path(""), &package);
            let scripts = scripts.into_iter();
            let scripts = scripts.map(|(event, script)| format!("{event}:{script}"));
            scripts.collect::<Vec<_>>().join(" ")
        };
        let all = json!({"scripts": {
            "postinstall": "c", "install": "b", "preinstall": "a", "test": "t", "prepare": "p"
        }});
        assert_eq!(names(all.clone()), "preinstall:a install:b postinstall:c");
        assert_eq!(names(json!({"scripts": {"install": ""}})), "");
        directory.write(&[("binding.gyp", "")]);
        assert_eq!(names(all), "preinstall:a install:b postinstall:c");
        assert_eq!(
            names(json!({"scripts": {"postinstall": "c"}})),
            "install:node-gyp rebuild postinstall:c"
        );
        assert_eq!(
            names(json!({"scripts": {"preinstall": "a"}})),
            "preinstall:a"
        );
        assert_eq!(names(json!({"gypfile": false})), "");
    }

    #[test]
    fn values_are_told_as_npm_does() {
        let mut out = Vec::new();
        let value = json!({"a": 1, "b": [true, false, null], "c": {"d": "x"}});
        tell("config", &value, &mut out);
        let out: Vec<_> = out.iter().map(|(n, v)| format!("{n}={v}")).collect();
        assert_eq!(
            out,
            [
                "config_a=1",
                "config_b_0=true",
                "config_b_1=",
                "config_b_2=",
                "config_c_d=x"
            ]
        );
    }
}
