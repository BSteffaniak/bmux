#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Installs the npm packages that a `package-lock.json` lists, into `node_modules`. It runs none
//! of their code but the install scripts of packages that the person allows.
//!
//! It also knows the project's own scripts ([`Project`]) and how to run one as `npm run` does.

mod base64;
mod bins;
mod error;
mod existing;
mod fetch;
mod files;
mod journal;
mod lock;
mod names;
mod npmrc;
mod plan;
mod process;
mod project;
mod scripts;
mod store;
mod swap;
mod tar;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod unpack;
mod vouch;
mod work;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

pub use error::{Error, Result};
pub use fetch::{Answer, Http, Network};
pub use npmrc::Environment;
pub use plan::Omit;
#[cfg(windows)]
pub use process::join_job;
pub use process::{Exit, Foreground, Say, shell_in_foreground};
pub use project::{Project, command_line};
pub use scripts::{Approval, installed_node};
pub use swap::{KEPT, Repaired};
pub use switchy_url::Url;
pub use workspaces::Workspaces;

use error::{io, wrong};
use files::Same;
use journal::Journal;
use lock::Lock;
use npmrc::Npmrc;
use plan::{Hash, Plan, System, Wanted, depth};
use scripts::{Due, Tools};
use store::Store;
use swap::{LIST, Step, Swap, is_there};
use unpack::Bounds;
use vouch::Tree;

/// What a person asks for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// What to leave out; `None` for what `.npmrc` or `NODE_ENV` says.
    pub omit: Option<Omit>,
    /// Take packages whose lock file entry has only a SHA-1 hash.
    pub allow_sha1: bool,
    /// Keep a `node_modules` with packages nobody knows of as [`KEPT`], and make a new one.
    pub replace: bool,
    /// Let packages be ten times as large as usual.
    pub raise_limits: bool,
    /// Packages whose install scripts run. They have to be there, each in one version.
    pub allow_scripts: Vec<Approval>,
    /// The same, for all projects: they need not be there.
    pub always_allow_scripts: Vec<Approval>,
}

/// The person's surroundings.
pub struct Around {
    /// Where their `.npmrc` is.
    pub home: Option<PathBuf>,
    /// Where bmux keeps what it can get again.
    pub cache: PathBuf,
    pub environment: Environment,
    pub network: Arc<dyn Network>,
    /// Ends the install when it is set. `node_modules` is then as it was. A script gets some time
    /// to end, unless it is set again.
    pub interrupted: Arc<AtomicBool>,
    /// Hears what install scripts print, from other threads.
    pub say: Say,
}

/// What was done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// What became of an earlier install that broke off.
    pub repaired: Repaired,
    /// Packages that are in `node_modules` now, and those of them that are the project's own.
    pub installed: usize,
    pub links: usize,
    /// Packages that were not wanted.
    pub omitted: usize,
    /// Optional packages that are for other systems.
    pub other_systems: Vec<String>,
    /// Where the lock file and the registries say that the packages come from.
    pub hosts: BTreeSet<String>,
    /// Registries that the project's own `.npmrc` names.
    pub project_registries: Vec<String>,
    /// The project's `.npmrc` has a token, which was not used.
    pub ignored_token: bool,
    /// Packages with install scripts, which did not run.
    pub with_scripts: Vec<String>,
    /// Those of them whose scripts the project's `package.json` would like to run.
    pub suggested: Vec<String>,
    /// Packages whose install scripts ran.
    pub ran: Vec<String>,
    /// Why optional packages were removed again: their scripts failed.
    pub failed: Vec<String>,
    /// Names with a dot in the old directory that went with it: scripts made new ones.
    pub lost: Vec<String>,
    /// How many packages were checked with SHA-1 only.
    pub sha1: usize,
    /// The old directory is now [`KEPT`].
    pub kept_old: bool,
}

/// Makes the `node_modules` of `project` as its lock file says. `progress` hears how many of how
/// many archives are unpacked.
///
/// # Errors
///
/// * Something is refused, cannot be had, or cannot be written. `node_modules` is as it was, or the
///   next call repairs it.
pub fn install(
    project: &Path,
    options: &Options,
    around: &Around,
    progress: &dyn Fn(usize, usize),
) -> Result<Report> {
    install_with(
        project,
        options,
        around,
        progress,
        &System::current(),
        &|_| Ok(()),
    )
}

fn install_with(
    project: &Path,
    options: &Options,
    around: &Around,
    progress: &dyn Fn(usize, usize),
    system: &System,
    step: Step<'_>,
) -> Result<Report> {
    let project = &fs::canonicalize(project).map_err(io("find", project))?;
    let asked = lock::read_package(project)?;
    let cache = around.cache.join("js-install");
    let mut journal = Journal::open(&cache, project)?;
    let mark = journal.mark()?;
    let broken_off = Swap::new(project, &mark, step);
    let repaired = broken_off.repair()?;
    journal.end()?;

    let lock = lock::read(project)?;
    let npmrc = Npmrc::read(around.home.as_deref(), project, &around.environment)?;
    let npmrc = Arc::new(npmrc);
    same_dependencies(&lock, "", &asked)?;
    let wanted = Wanted {
        omit: omitted(options, &npmrc, &around.environment)?,
        allow_sha1: options.allow_sha1,
        system: system.clone(),
    };
    let plan = plan::plan(&lock, &npmrc, &wanted)?;
    let approved = scripts::approved(&plan, &options.allow_scripts, &options.always_allow_scripts)?;
    check_own(project, &lock, &plan)?;
    let keep_old = existing::check(&project.join("node_modules"), options.replace)?;
    if keep_old && is_there(&project.join(KEPT))? {
        return wrong(format!(
            "There is a {KEPT} already. Rename or delete it first"
        ));
    }

    let mut report = Report {
        repaired,
        links: plan.links.len(),
        omitted: plan.omitted,
        other_systems: plan.other_systems.clone(),
        hosts: plan
            .archives
            .iter()
            .map(|archive| archive.address.host_str().to_string())
            .collect(),
        project_registries: npmrc.by_project().map(str::to_string).collect(),
        ignored_token: npmrc.ignored_token,
        sha1: plan
            .archives
            .iter()
            .filter(|archive| matches!(archive.hash, Hash::Sha1(_)))
            .count(),
        kept_old: keep_old,
        ..Report::default()
    };
    let mark = journal.begin()?;
    let swap = Swap::new(project, &mark, step);
    let new = swap.begin()?;
    let made = make(
        &new, project, &lock, &npmrc, &plan, &approved, options, around, &cache, progress,
    );
    let made = match made {
        Ok(_) if around.interrupted.load(Ordering::Relaxed) => Err(Error::Interrupted),
        made => made,
    };
    let made = match made {
        Ok(made) => made,
        Err(error) => {
            // The first error says more than one of tidying up after it.
            if swap.delete_new().is_ok() {
                let _ = journal.end();
            }
            return Err(error);
        }
    };
    if let Some(tools) = &made.tools {
        let run = scripts::Run {
            current: &project.join("node_modules"),
            lock: &lock,
            plan: &plan,
            npmrc: &npmrc,
            tools,
            around,
            journal: journal.file(),
            step,
        };
        swap.place(keep_old, true)?;
        (report.installed, report.failed) = match run_scripts(&run, &swap, &made, keep_old) {
            Ok(done) => done,
            Err((error, is_undone)) => {
                if is_undone {
                    let _ = journal.end();
                }
                return Err(error);
            }
        };
        report.ran = made.due.iter().map(|due| due.label.clone()).collect();
    } else {
        swap.finish(keep_old)?;
        report.installed = made.folders.len();
    }
    // If that fails, the next install finds nothing to repair.
    let _ = journal.end();
    report.suggested = scripts::suggested(&asked, &made.with_scripts);
    report.with_scripts = made.with_scripts;
    let lost = &broken_off.lost() | &swap.lost();
    report.lost = lost.into_iter().collect();
    Ok(report)
}

/// What to leave out: what the person asks for, or `.npmrc`, or `NODE_ENV`.
fn omitted(options: &Options, npmrc: &Npmrc, environment: &Environment) -> Result<Omit> {
    if let Some(omit) = options.omit {
        return Ok(omit);
    }
    if !npmrc.omit.is_empty() {
        return Omit::from_words(npmrc.omit.iter().map(String::as_str))
            .map_err(|error| Error::Message(format!(".npmrc: {error}")));
    }
    let is_production = |value: &String| value == "production";
    Ok(Omit {
        dev: environment.get("NODE_ENV").is_some_and(is_production),
        ..Omit::default()
    })
}

/// Runs the scripts that are due in the directory that is in its place now, and lets the old one
/// go. Returns how many packages are left, and why optional ones were removed. If a script fails,
/// the old directory comes back; the error says whether it did.
fn run_scripts(
    run: &scripts::Run<'_>,
    swap: &Swap<'_>,
    made: &Made,
    keep_old: bool,
) -> std::result::Result<(usize, Vec<String>), (Error, bool)> {
    let left = |error| (error, false);
    let removed = run.all(&made.due).map_err(left)?;
    let listed = removed.and_then(|removed| {
        let is_there = |folder: &&str| below(run.current, folder).symlink_metadata().is_ok();
        let folders = made.folders.iter().map(String::as_str).filter(is_there);
        // Scripts may have made some more.
        let folders: Vec<&str> = folders.collect();
        let project = run.current.parent().unwrap_or(run.current);
        write_list(run.current, project, run.lock, run.plan, &folders)?;
        Ok((folders.len(), removed))
    });
    match listed {
        Ok((count, removed)) => {
            swap.scripts_ran(keep_old).map_err(left)?;
            let why = removed.into_iter().map(|removed| removed.why).collect();
            Ok((count, why))
        }
        Err(error) => match swap.undo() {
            Ok(()) => Err((error, true)),
            Err(Error::Interrupted) => Err((Error::Interrupted, false)),
            Err(undo) => {
                let message = format!("{error}. That could not be undone: {undo}. Run this again");
                Err((Error::Message(message), false))
            }
        },
    }
}

/// Whether the project's own packages are in it, and as the lock file has them.
fn check_own(project: &Path, lock: &Lock, plan: &Plan) -> Result<()> {
    for (_, target) in &plan.links {
        let folder = project.join(target);
        let real = fs::canonicalize(&folder).map_err(io("find", &folder))?;
        if !real.starts_with(project) {
            return wrong(format!("'{target}' leads out of this project"));
        }
        same_dependencies(lock, target, &lock::read_package(&folder)?)?;
    }
    Ok(())
}

fn same_dependencies(lock: &Lock, folder: &str, asked: &lock::Package) -> Result<()> {
    let difference = lock
        .packages
        .get(folder)
        .and_then(|locked| lock::difference(asked, locked));
    let Some(difference) = difference else {
        return Ok(());
    };
    let of = if folder.is_empty() {
        String::new()
    } else {
        format!(" of '{folder}'")
    };
    wrong(format!(
        "package.json{of} and {} do not fit: {difference}. Run `npm install` to renew the lock file",
        lock.file
    ))
}

/// What is in the new directory.
struct Made {
    folders: Vec<String>,
    /// Those with install scripts that will not run.
    with_scripts: Vec<String>,
    due: Vec<Due>,
    /// What the scripts that are due need; `None` if there are none.
    tools: Option<Tools>,
}

/// Makes everything in `new`.
#[allow(
    clippy::too_many_arguments,
    reason = "the steps of one function, split for reading"
)]
fn make(
    new: &Path,
    project: &Path,
    lock: &Lock,
    npmrc: &Arc<Npmrc>,
    plan: &Plan,
    approved: &BTreeSet<usize>,
    options: &Options,
    around: &Around,
    cache: &Path,
    progress: &dyn Fn(usize, usize),
) -> Result<Made> {
    let same = Same::of(new)?;
    one_name(plan.folders(), same)?;
    let mut bounds = Bounds::default();
    if options.raise_limits {
        bounds.archive_bytes *= 10;
        bounds.bytes *= 10;
        bounds.files *= 10;
    }
    let staging = new.join(".unpacking");
    fs::create_dir(&staging).map_err(io("create", &staging))?;
    let shared = work::Shared {
        interrupted: Arc::clone(&around.interrupted),
        network: Arc::clone(&around.network),
        npmrc: Arc::clone(npmrc),
        store: Arc::new(Store::new(cache.join("archives"))),
        only_fetch: false,
        bounds,
        rules: unpack::Rules {
            same,
            windows: cfg!(windows),
        },
        staging: staging.clone(),
    };
    shared.store.tidy();
    work::unpack_all(shared.clone(), &plan.archives, progress)?;

    // Outer folders first. What the lock file lists replaces what came in an outer archive.
    for (i, archive) in plan.archives.iter().enumerate() {
        let to = below(new, &archive.folder);
        clear(&to)?;
        let from = staging.join(i.to_string());
        fs::rename(&from, &to).map_err(io("move", &from))?;
    }
    fs::remove_dir(&staging).map_err(io("delete", &staging))?;
    let mut missing = BTreeSet::new();
    for folder in &plan.bundled {
        if !below(new, folder).is_dir() {
            if !lock.packages[folder].optional {
                return wrong(format!(
                    "'{folder}' has to come in the archive of the package around it, but does not"
                ));
            }
            missing.insert(folder.as_str());
        }
    }
    for (folder, target) in &plan.links {
        let to = below(new, folder);
        clear(&to)?;
        link(&to, folder, target)?;
    }
    let folders: Vec<&str> = plan
        .folders()
        .filter(|folder| !missing.contains(folder))
        .collect();
    make_commands(new, project, lock, plan, &folders)?;
    write_list(new, project, lock, plan, &folders)?;

    let tree = Tree {
        project,
        new,
        plan,
        npmrc,
    };
    let (due, vouched) = scripts::due(&tree, approved)?;
    fetch_unvouched(shared, plan, &vouched)?;
    let tools = if due.is_empty() {
        None
    } else {
        Some(Tools::find(&around.environment, project, &due)?)
    };
    let with_scripts: BTreeSet<String> = folders
        .iter()
        .filter(|folder| lock.packages[**folder].in_bundle || !lock.packages[**folder].link)
        .filter(|folder| !due.iter().any(|due| due.folder == ***folder))
        .filter(|folder| {
            let folder = below(new, folder);
            !scripts::of(&folder, &scripts::read_package(&folder)).is_empty()
        })
        .map(|folder| label(lock, folder))
        .collect();
    Ok(Made {
        folders: folders.into_iter().map(str::to_string).collect(),
        with_scripts: with_scripts.into_iter().collect(),
        due,
        tools,
    })
}

/// Fetches those of the `vouched` archives again that were in the store, but from elsewhere. If the
/// address has something else, the hash is wrong. A project could have put its own archive into the
/// store, and name the registry's address with that hash later.
fn fetch_unvouched(shared: work::Shared, plan: &Plan, vouched: &BTreeSet<usize>) -> Result<()> {
    let archives = vouched.iter().map(|i| &plan.archives[*i]);
    let archives: Vec<_> = archives
        // Those with a SHA-1 only are never taken from the store.
        .filter(|archive| matches!(archive.hash, Hash::Sha512(_)))
        .filter(|archive| {
            let address = archive.address.as_str();
            !shared.store.came_from(&archive.hash, address)
        })
        .cloned()
        .collect();
    let shared = work::Shared {
        only_fetch: true,
        ..shared
    };
    work::unpack_all(shared, &archives, &|_, _| {})
}

/// An error if two of the `folders`, or folders around them, are one to the file system but have
/// different names: one could be a link, and the other lead through it.
fn one_name<'a>(folders: impl Iterator<Item = &'a str>, same: Same) -> Result<()> {
    let mut names: BTreeMap<String, &str> = BTreeMap::new();
    for folder in folders {
        let ends = folder.match_indices('/').map(|(end, _)| end);
        for part in ends.chain([folder.len()]).map(|end| &folder[..end]) {
            let other = *names.entry(same.key(part).into_owned()).or_insert(part);
            if other != part {
                return wrong(format!("'{other}' and '{part}' are one name here"));
            }
        }
    }
    Ok(())
}

/// The place of `node_modules/…` in the directory that becomes `node_modules`.
fn below(new: &Path, folder: &str) -> PathBuf {
    new.join(folder.strip_prefix("node_modules/").unwrap_or(folder))
}

/// Makes room for a package: what is around it, and nothing at its place.
fn clear(to: &Path) -> Result<()> {
    if let Some(around) = to.parent() {
        fs::create_dir_all(around).map_err(io("create", around))?;
    }
    if is_there(to)? {
        // Of a link only the link itself goes.
        let is_directory = to.symlink_metadata().is_ok_and(|to| to.is_dir());
        let delete = if is_directory {
            fs::remove_dir_all(to)
        } else {
            fs::remove_file(to)
        };
        delete.map_err(io("delete", to))?;
    }
    Ok(())
}

/// Links the folder of a package to one of the project's own, relatively.
fn link(to: &Path, folder: &str, target: &str) -> Result<()> {
    let up = "../".repeat(folder.matches('/').count());
    let target = format!("{up}{target}");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(target.replace('/', "\\"), to);
    #[cfg(not(windows))]
    let made = std::os::unix::fs::symlink(&target, to);
    made.map_err(io("create the link", to))
}

fn label(lock: &Lock, folder: &str) -> String {
    let package = &lock.packages[folder];
    let in_folder = folder.rsplit("node_modules/").next().unwrap_or(folder);
    let name = package.name.as_deref().unwrap_or(in_folder);
    let version = package.version.as_deref().unwrap_or("?");
    format!("{name}@{version}")
}

fn make_commands(
    new: &Path,
    project: &Path,
    lock: &Lock,
    plan: &Plan,
    folders: &[&str],
) -> Result<()> {
    let mut folders = folders.to_vec();
    folders.sort_by_key(|folder| (depth(folder), *folder));
    let links: BTreeMap<&str, &str> = plan
        .links
        .iter()
        .map(|(folder, target)| (folder.as_str(), target.as_str()))
        .collect();
    for folder in folders {
        let own = links.get(folder);
        let package = &lock.packages[*own.unwrap_or(&folder)];
        let start = folder.rfind("node_modules/").unwrap_or(0) + "node_modules/".len();
        let (around, name) = folder.split_at(start);
        for command in bins::commands(name, package.bin.as_ref()) {
            // The files of one of the project's own packages may be anywhere in the project.
            let within = own.map(|_| project);
            bins::link(&below(new, around), &command, name, within)?;
        }
    }
    Ok(())
}

/// Leaves the list that npm leaves as well: what is there, so that the next install can tell
/// what somebody else put there.
fn write_list(
    new: &Path,
    project: &Path,
    lock: &Lock,
    plan: &Plan,
    folders: &[&str],
) -> Result<()> {
    let mut packages = serde_json::Map::new();
    let targets = plan.links.iter().map(|(_, target)| target.as_str());
    for folder in folders.iter().copied().chain(targets) {
        packages.insert(folder.to_string(), lock.raw["packages"][folder].clone());
    }
    // What came in an archive without being listed.
    for (path, _) in existing::packages(new)? {
        packages
            .entry(path)
            .or_insert_with(|| json!({"extraneous": true}));
    }
    packages.sort_keys();
    let name = lock.raw.get("name").cloned().unwrap_or_else(|| {
        let name = project.file_name().unwrap_or_default();
        Value::String(name.to_string_lossy().into_owned())
    });
    let mut list = json!({"name": name, "lockfileVersion": 3, "requires": true});
    list["packages"] = Value::Object(packages);
    if let Some(version) = lock.raw.get("version") {
        list["version"] = version.clone();
    }
    let path = new.join(LIST);
    let text = serde_json::to_string_pretty(&list).unwrap_or_default();
    fs::write(&path, text + "\n").map_err(io("write", &path))
}
