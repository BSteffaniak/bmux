#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Installs the npm packages that a `package-lock.json` lists, into `node_modules`. It runs none
//! of their code.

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
mod store;
mod swap;
mod tar;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod unpack;
mod work;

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
pub use swap::{KEPT, Repaired};
pub use switchy_url::Url;

use error::{io, wrong};
use files::Same;
use journal::Journal;
use lock::Lock;
use npmrc::Npmrc;
use plan::{Hash, Plan, System, Wanted, depth};
use store::Store;
use swap::{LIST, Step, Swap, is_there};
use unpack::Bounds;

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
}

/// The person's surroundings.
pub struct Around {
    /// Where their `.npmrc` is.
    pub home: Option<PathBuf>,
    /// Where bmux keeps what it can get again.
    pub cache: PathBuf,
    pub environment: Environment,
    pub network: Arc<dyn Network>,
    /// Ends the install when it is set. `node_modules` is then as it was.
    pub interrupted: Arc<AtomicBool>,
}

/// What was done.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    let repaired = Swap::new(project, &journal.mark()?, step).repair()?;
    journal.end()?;

    let lock = lock::read(project)?;
    let npmrc = Npmrc::read(around.home.as_deref(), project, &around.environment)?;
    same_dependencies(&lock, "", &asked)?;
    let wanted = Wanted {
        omit: match options.omit {
            Some(omit) => omit,
            None if !npmrc.omit.is_empty() => {
                Omit::from_words(npmrc.omit.iter().map(String::as_str))
                    .map_err(|error| Error::Message(format!(".npmrc: {error}")))?
            }
            None => Omit {
                dev: around
                    .environment
                    .get("NODE_ENV")
                    .is_some_and(|v| v == "production"),
                ..Omit::default()
            },
        },
        allow_sha1: options.allow_sha1,
        system: system.clone(),
    };
    let plan = plan::plan(&lock, &npmrc, &wanted)?;
    for (_, target) in &plan.links {
        let folder = project.join(target);
        let real = fs::canonicalize(&folder).map_err(io("find", &folder))?;
        if !real.starts_with(project) {
            return wrong(format!("'{target}' leads out of this project"));
        }
        same_dependencies(&lock, target, &lock::read_package(&folder)?)?;
    }
    let keep_old = existing::check(&project.join("node_modules"), options.replace)?;
    if keep_old && is_there(&project.join(KEPT))? {
        return wrong(format!(
            "There is a {KEPT} already. Rename or delete it first"
        ));
    }

    let mut report = Report {
        repaired,
        installed: 0,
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
        with_scripts: Vec::new(),
        sha1: plan
            .archives
            .iter()
            .filter(|archive| matches!(archive.hash, Hash::Sha1(_)))
            .count(),
        kept_old: keep_old,
    };
    let mark = journal.begin()?;
    let swap = Swap::new(project, &mark, step);
    let new = swap.begin()?;
    let made = make(
        &new, project, &lock, npmrc, &plan, options, around, &cache, progress,
    );
    let made = made.and_then(|(installed, with_scripts)| {
        report.installed = installed;
        report.with_scripts = with_scripts;
        if around.interrupted.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        Ok(())
    });
    if let Err(error) = made {
        // The first error says more than one of tidying up after it.
        if swap.delete_new().is_ok() {
            let _ = journal.end();
        }
        return Err(error);
    }
    swap.finish(keep_old)?;
    // If that fails, the next install finds nothing to repair.
    let _ = journal.end();
    Ok(report)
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

/// Makes everything in `new`; returns how many packages there are and which have install scripts.
#[allow(
    clippy::too_many_arguments,
    reason = "the steps of one function, split for reading"
)]
fn make(
    new: &Path,
    project: &Path,
    lock: &Lock,
    npmrc: Npmrc,
    plan: &Plan,
    options: &Options,
    around: &Around,
    cache: &Path,
    progress: &dyn Fn(usize, usize),
) -> Result<(usize, Vec<String>)> {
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
        npmrc,
        store: Store::new(cache.join("archives")),
        bounds,
        rules: unpack::Rules {
            same,
            windows: cfg!(windows),
        },
        staging: staging.clone(),
    };
    work::unpack_all(shared, &plan.archives, progress)?;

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
    let with_scripts: BTreeSet<String> = folders
        .iter()
        .filter(|folder| lock.packages[**folder].in_bundle || !lock.packages[**folder].link)
        .filter(|folder| has_scripts(&below(new, folder)))
        .map(|folder| label(lock, folder))
        .collect();
    write_list(new, project, lock, plan, &folders)?;
    Ok((folders.len(), with_scripts.into_iter().collect()))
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

/// Whether npm would run something when it installs the package in `folder`.
fn has_scripts(folder: &Path) -> bool {
    let text = fs::read_to_string(folder.join("package.json")).unwrap_or_default();
    let package: Value = serde_json::from_str(&text).unwrap_or_default();
    let scripts = &package["scripts"];
    let has = |name: &str| {
        scripts[name]
            .as_str()
            .is_some_and(|script| !script.is_empty())
    };
    has("preinstall")
        || has("install")
        || has("postinstall")
        || package["gypfile"] != Value::Bool(false) && folder.join("binding.gyp").is_file()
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
