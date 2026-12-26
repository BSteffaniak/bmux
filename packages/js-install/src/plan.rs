//! What an install does: which archives go where, and what is left out.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use switchy_url::Url;

use crate::base64;
use crate::error::{Result, wrong};
use crate::lock::{Lock, Package, Texts};
use crate::names::{folder, is_inside};
use crate::npmrc::{DEFAULT_HOST, Npmrc, with_slash};

/// Digests of the strongest known kind: the archive has to have one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hash {
    Sha512(Vec<[u8; 64]>),
    Sha1(Vec<[u8; 20]>),
}

impl Hash {
    pub fn parse(integrity: &str) -> Option<Self> {
        fn digests<const N: usize>(integrity: &str, kind: &str) -> Vec<[u8; N]> {
            let digest = |entry: &str| {
                let text = entry.strip_prefix(kind)?;
                let text = text.split_once('?').map_or(text, |(text, _)| text);
                base64::decode(text)?.try_into().ok()
            };
            integrity.split_whitespace().filter_map(digest).collect()
        }
        let strong = digests(integrity, "sha512-");
        if !strong.is_empty() {
            return Some(Self::Sha512(strong));
        }
        // One that cannot be read is no reason to take a weaker one.
        if integrity.contains("sha512-") {
            return None;
        }
        let weak = digests(integrity, "sha1-");
        (!weak.is_empty()).then_some(Self::Sha1(weak))
    }
}

/// The system packages are chosen for, in Node's words.
#[derive(Debug, Clone)]
pub struct System {
    pub os: String,
    pub cpu: String,
    pub libc: Option<String>,
}

impl System {
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            os => os,
        };
        let cpu = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "x86" => "ia32",
            "aarch64" => "arm64",
            "loongarch64" => "loong64",
            "powerpc64" => "ppc64",
            "mips" if cfg!(target_endian = "little") => "mipsel",
            cpu => cpu,
        };
        Self {
            os: os.to_string(),
            cpu: cpu.to_string(),
            libc: (os == "linux").then(libc),
        }
    }

    fn fits(&self, package: &Package) -> bool {
        let is_in = |value: Option<&str>, list: &Option<Texts>| {
            let Some(list) = list.as_ref().map(Texts::as_slice) else {
                return true;
            };
            if list.len() == 1 && list[0] == "any" {
                return true;
            }
            let refused =
                |entry: &String| entry.strip_prefix('!').is_some_and(|e| Some(e) == value);
            let named = |entry: &String| Some(entry.as_str()) == value;
            !list.iter().any(refused)
                && (list.iter().any(named) || list.iter().all(|entry| entry.starts_with('!')))
        };
        is_in(Some(&self.os), &package.os)
            && is_in(Some(&self.cpu), &package.cpu)
            && (package.libc.is_none()
                || self.libc.is_some() && is_in(self.libc.as_deref(), &package.libc))
    }
}

/// The C library of a Linux system: npm looks into `ldd`, too.
fn libc() -> String {
    let ldd = std::fs::read("/usr/bin/ldd").unwrap_or_default();
    let has = |text: &str| ldd.windows(text.len()).any(|part| part == text.as_bytes());
    let has_loader = || {
        let files = std::fs::read_dir("/lib").into_iter().flatten().flatten();
        let names = files.map(|file| file.file_name());
        names
            .into_iter()
            .any(|name| name.to_string_lossy().starts_with("ld-musl-"))
    };
    let is_musl = has("musl") || !has("GNU C Library") && has_loader();
    if is_musl { "musl" } else { "glibc" }.to_string()
}

/// Kinds of packages that are left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Omit {
    pub dev: bool,
    pub optional: bool,
    pub peer: bool,
}

impl Omit {
    /// From npm's words for them.
    ///
    /// # Errors
    ///
    /// * One is none of these.
    pub fn from_words<'a>(words: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut omit = Self::default();
        for word in words {
            match word {
                "dev" => omit.dev = true,
                "optional" => omit.optional = true,
                "peer" => omit.peer = true,
                _ => return wrong(format!("omit is dev, optional or peer, not '{word}'")),
            }
        }
        Ok(omit)
    }
}

/// An archive and the folder its files go into.
#[derive(Debug, Clone)]
pub struct Archive {
    pub folder: String,
    /// In the registry, as the lock file has it.
    pub name: String,
    pub version: Option<String>,
    /// `name@version`, as the lock file says.
    pub label: String,
    pub address: Url,
    pub hash: Hash,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Outer folders before those in them.
    pub archives: Vec<Archive>,
    /// Folders that have to come in the archive of a package around them.
    pub bundled: Vec<String>,
    /// Folders that lead to one of the project's own (`target`, from the project).
    pub links: Vec<(String, String)>,
    /// Optional packages that are for other systems.
    pub other_systems: Vec<String>,
    /// How many are left out because they were not wanted.
    pub omitted: usize,
}

impl Plan {
    /// Every folder that will be there, with its entry in the lock file.
    pub fn folders(&self) -> impl Iterator<Item = &str> {
        let archives = self.archives.iter().map(|archive| archive.folder.as_str());
        let links = self.links.iter().map(|(folder, _)| folder.as_str());
        archives
            .chain(self.bundled.iter().map(String::as_str))
            .chain(links)
    }
}

/// What is wanted.
pub struct Wanted {
    pub omit: Omit,
    pub allow_sha1: bool,
    pub system: System,
}

/// How deep a folder is, for an order with outer ones first.
pub fn depth(folder: &str) -> usize {
    folder.matches("node_modules/").count()
}

/// Works out what to do.
///
/// # Errors
///
/// * The lock file asks for something that is refused; the message names the package.
pub fn plan(lock: &Lock, npmrc: &Npmrc, wanted: &Wanted) -> Result<Plan> {
    let omitted = |package: &Package| {
        let Omit {
            dev,
            optional,
            peer,
        } = wanted.omit;
        package.extraneous
            || dev && package.dev
            || peer && package.peer
            || optional && package.optional
            || dev && optional && package.dev_optional
    };
    let mut kept: BTreeSet<&str> = lock
        .packages
        .iter()
        .filter(|(folder, package)| !folder.is_empty() && !omitted(package))
        .map(|(folder, _)| folder.as_str())
        .collect();
    let all = lock.packages.iter();
    let mut plan = Plan {
        omitted: all
            .filter(|(folder, package)| !folder.is_empty() && omitted(package))
            .count(),
        ..Plan::default()
    };
    leave_out_other_systems(lock, wanted, &mut kept, &mut plan)?;

    let mut order: Vec<&str> = kept.iter().copied().collect();
    order.sort_by_key(|folder| (depth(folder), *folder));
    let mut targets = BTreeSet::new();
    for path in order {
        let package = &lock.packages[path];
        let Some(names) = folder(path) else {
            continue;
        };
        let mut outer = path;
        while let Some(end) = outer.rfind("/node_modules/") {
            outer = &path[..end];
            if lock.packages.get(outer).is_some_and(|package| package.link) {
                return wrong(format!(
                    "{}: '{path}' is in a folder that is a link",
                    lock.file
                ));
            }
        }
        let name = names.last().copied().unwrap_or_default();
        let label = label(package, name);
        if package.in_bundle {
            plan.bundled.push(path.to_string());
        } else if package.link {
            let target = target(lock, package, &label)?;
            targets.insert(target);
            plan.links.push((path.to_string(), target.to_string()));
        } else {
            let own = package.name.as_deref().unwrap_or(name);
            let address = address(package, own, &label, npmrc)?;
            let hash = hash(package, &label, wanted)?;
            plan.archives.push(Archive {
                folder: path.to_string(),
                name: own.to_string(),
                version: package.version.clone(),
                label,
                address,
                hash,
            });
        }
    }
    // What is in no `node_modules` of the project's own.
    for path in kept.iter().filter(|path| folder(path).is_none()) {
        if let Some((outer, _)) = path.split_once("/node_modules/") {
            if targets.contains(outer) {
                return wrong(format!(
                    "'{outer}' needs its own node_modules, which bmux js install cannot make yet"
                ));
            }
            if outer.is_empty() || outer.starts_with("node_modules") {
                return wrong(format!(
                    "{}: '{path}' is no folder for a package",
                    lock.file
                ));
            }
        } else if path.starts_with("node_modules") {
            return wrong(format!(
                "{}: '{path}' is no folder for a package",
                lock.file
            ));
        }
    }
    Ok(plan)
}

fn label(package: &Package, folder: &str) -> String {
    let name = package.name.as_deref().unwrap_or(folder);
    let version = package.version.as_ref();
    version.map_or_else(|| name.to_string(), |version| format!("{name}@{version}"))
}

fn target<'a>(lock: &Lock, package: &'a Package, label: &str) -> Result<&'a str> {
    let target = package.resolved.as_deref().unwrap_or_default();
    if !is_inside(target) || target.split('/').any(|part| part == "node_modules") {
        return wrong(format!(
            "{label} is a link to '{target}', which is not a folder of this project"
        ));
    }
    if !lock.packages.contains_key(target) {
        return wrong(format!(
            "{label} is a link to '{target}', which {} does not list",
            lock.file
        ));
    }
    Ok(target)
}

fn address(package: &Package, name: &str, label: &str, npmrc: &Npmrc) -> Result<Url> {
    let Some(resolved) = package.resolved.as_deref() else {
        return wrong(format!(
            "{label} has no address; run `npm install` to renew the lock file"
        ));
    };
    let refused = |why: &str| wrong(format!("{label} {why}: {resolved}"));
    let Ok(mut address) = Url::parse(resolved) else {
        return refused("does not come from a registry");
    };
    if !address.username().is_empty() || !address.password().is_empty() {
        return wrong(format!("{label} has a password in its address"));
    }
    if !matches!(address.scheme(), "http" | "https") {
        return refused("does not come from a registry");
    }
    if address.host_str() == DEFAULT_HOST
        && let Some(registry) = npmrc.registry(name)
    {
        let base = with_slash(registry.url.path());
        let path = address.path();
        let path = if path.starts_with(&base) {
            path.to_string()
        } else {
            format!("{}{path}", base.trim_end_matches('/'))
        };
        let mut url = registry.url.clone();
        url.set_search(address.search());
        url.set_pathname(&path);
        address = url;
    }
    if address.scheme() == "http" && !npmrc.allows_http(&address) {
        return refused("would be fetched without https");
    }
    address.set_hash("");
    Ok(address)
}

fn hash(package: &Package, label: &str, wanted: &Wanted) -> Result<Hash> {
    match package.integrity.as_deref().and_then(Hash::parse) {
        None => wrong(format!(
            "{label} has no hash that can be checked; run `npm install` to renew the lock file"
        )),
        Some(Hash::Sha1(_)) if !wanted.allow_sha1 => wrong(format!(
            "{label} has only a SHA-1 hash, which can be forged. Run `npm install` to renew the \
             lock file, or allow it with --allow-sha1, or with install_allow_sha1 = true in \
             [plugins.settings.\"bmux.js\"] of bmux.toml"
        )),
        Some(hash) => Ok(hash),
    }
}

/// Takes out what is for other systems, and what only that needs. An error if something that is
/// not optional is.
fn leave_out_other_systems(
    lock: &Lock,
    wanted: &Wanted,
    kept: &mut BTreeSet<&str>,
    plan: &mut Plan,
) -> Result<()> {
    let mut unfit = Vec::new();
    for path in kept.iter().copied() {
        let package = &lock.packages[path];
        if folder(path).is_none() || wanted.system.fits(package) {
            continue;
        }
        let name = path.rsplit("node_modules/").next().unwrap_or(path);
        let label = label(package, name);
        if !(package.optional || package.dev_optional && wanted.omit.dev) {
            let System { os, cpu, .. } = &wanted.system;
            return wrong(format!("{label} is not for this system ({os}, {cpu})"));
        }
        plan.other_systems.push(label);
        unfit.push(path);
    }
    if unfit.is_empty() {
        return Ok(());
    }
    let graph = Graph::new(lock, kept);
    let mut gone = BTreeSet::new();
    for path in unfit {
        gone.extend(graph.optional_part(path));
    }
    // With what is in their folders.
    kept.retain(|path| {
        let mut path = *path;
        loop {
            if gone.contains(path) {
                return false;
            }
            match path.rfind("/node_modules/") {
                Some(end) => path = &path[..end],
                None => return true,
            }
        }
    });
    Ok(())
}

/// Who needs whom.
#[derive(Default)]
struct Graph<'a> {
    needs: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// Who needs a package; `true` if it can do without.
    needed_by: BTreeMap<&'a str, BTreeSet<(&'a str, bool)>>,
}

impl<'a> Graph<'a> {
    fn new(lock: &'a Lock, kept: &BTreeSet<&'a str>) -> Self {
        let mut graph = Self::default();
        let all = kept.iter().map(|path| (*path, &lock.packages[*path]));
        for (from, package) in all.chain([("", &lock.packages[""])]) {
            let optional = package
                .optional_dependencies
                .keys()
                .map(|name| (name, true));
            let normal = package
                .dependencies
                .keys()
                .map(|name| (name, package.optional_dependencies.contains_key(name)));
            let peers = package.peer_dependencies.keys().map(|name| {
                let meta = package.peer_dependencies_meta.get(name);
                (name, meta.is_some_and(|meta| meta.optional))
            });
            let dev = package.dev_dependencies.keys().map(|name| (name, false));
            for (name, can_do_without) in normal.chain(optional).chain(peers).chain(dev) {
                if let Some(to) = found_from(kept, from, name) {
                    graph.needs.entry(from).or_default().insert(to);
                    let by = graph.needed_by.entry(to).or_default();
                    by.insert((from, can_do_without));
                }
            }
        }
        graph
    }

    /// An optional package that cannot be had, those that cannot do without it, and what only
    /// these need.
    fn optional_part(&self, path: &'a str) -> BTreeSet<&'a str> {
        let mut part = BTreeSet::from([path]);
        let mut open = VecDeque::from([path]);
        while let Some(path) = open.pop_front() {
            for (from, can_do_without) in self.needed_by.get(path).into_iter().flatten() {
                if !can_do_without && !from.is_empty() && part.insert(from) {
                    open.push_back(from);
                }
            }
        }
        let certain = part.clone();
        open.extend(&part);
        while let Some(path) = open.pop_front() {
            for to in self.needs.get(path).into_iter().flatten() {
                if part.insert(to) {
                    open.push_back(to);
                }
            }
        }
        loop {
            let needed: Vec<&str> = part
                .iter()
                .copied()
                .filter(|path| !certain.contains(path))
                .filter(|path| {
                    let by = self.needed_by.get(path).into_iter().flatten();
                    by.into_iter().any(|(from, _)| !part.contains(from))
                })
                .collect();
            if needed.is_empty() {
                return part;
            }
            for path in needed {
                part.remove(path);
            }
        }
    }
}

/// The folder `name` leads to from a package in `from`: that in the nearest `node_modules`.
fn found_from<'a>(kept: &BTreeSet<&'a str>, from: &str, name: &str) -> Option<&'a str> {
    let mut outer = from;
    loop {
        let path = if outer.is_empty() {
            format!("node_modules/{name}")
        } else {
            format!("{outer}/node_modules/{name}")
        };
        if let Some(found) = kept.get(path.as_str()) {
            return Some(found);
        }
        if outer.is_empty() {
            return None;
        }
        outer = outer
            .rfind("/node_modules/")
            .map_or("", |end| &outer[..end]);
    }
}
