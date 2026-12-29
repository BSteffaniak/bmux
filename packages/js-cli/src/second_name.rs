//! Other names for this program: links to it in its data directory.
//!
//! - `bmuxjs`, for one that runs scripts only as a command of it, as `bmux` does. Scripts start
//!   `process.execPath` with another script, and the program runs scripts when it is started by
//!   that name (`script_name.rs` of `bmux_cli`).
//! - `bin/node`, which the scripts of a `package.json` find first in `PATH`. By that name the
//!   program takes the arguments of Node.
//!
//! - `managers/npm` and others, which these scripts find last in `PATH`, so only if they are not
//!   installed (`manager.rs`).
//!
//! They stay there: runs at the same time share them, and none has to clean up.
//!
//! What is there is only used if nobody else can have put it there, and nothing is replaced.

#[cfg(any(feature = "interrupt", all(test, unix)))]
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, Metadata};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(any(feature = "interrupt", all(test, unix)))]
use crate::AS_NODE;
use crate::manager::Manager;

const NAME: &str = if cfg!(windows) {
    "bmuxjs.exe"
} else {
    "bmuxjs"
};

/// The directory for `PATH` in the one of a program, and what is in it.
const NODE_PLACE: &str = "bin";
const NODE: &str = if cfg!(windows) { "node.exe" } else { "node" };

/// The directory for the end of `PATH`.
const MANAGERS_PLACE: &str = "managers";

/// The directory of all links, in the one of the program's data.
const PLACE: [&str; 2] = ["js", "names"];

/// The link to this program in the directory `data`, which is made if it is not there. None if
/// that is not possible, or not safe.
pub fn find(data: &Path) -> Option<PathBuf> {
    // Without links: this may be one, on macOS.
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    link_to(&program, data, None, NAME).ok().flatten()
}

/// The same for the link called `node`, which is alone in its directory.
///
/// # Errors
///
/// * It is not possible.
pub fn find_node(data: &Path) -> io::Result<Option<PathBuf>> {
    let program = std::env::current_exe()?.canonicalize()?;
    if let Some(parent) = data.parent() {
        fs::create_dir_all(parent)?;
    }
    link_to(&program, data, Some(NODE_PLACE), NODE)
}

/// The directory in which this program is called as each of [`Manager::ALL`]. None if that is not
/// possible, or not safe.
pub fn find_managers(data: &Path) -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    managers_in(&program, data).ok().flatten()
}

fn file_of(manager: Manager) -> String {
    let ending = if cfg!(windows) { ".cmd" } else { "" };
    format!("{}{ending}", manager.name())
}

#[cfg(unix)]
fn managers_in(program: &Path, data: &Path) -> io::Result<Option<PathBuf>> {
    let mut place = None;
    for manager in Manager::ALL {
        let link = link_to(program, data, Some(MANAGERS_PLACE), &file_of(manager))?;
        let Some(link) = link else {
            return Ok(None);
        };
        place = link.parent().map(Path::to_path_buf);
    }
    Ok(place)
}

/// There they are files that start this program, which npm has, too.
#[cfg(not(unix))]
fn managers_in(program: &Path, data: &Path) -> io::Result<Option<PathBuf>> {
    let Some(link) = link_to(program, data, None, NAME)? else {
        return Ok(None);
    };
    let place = link.with_file_name(MANAGERS_PLACE);
    if !is_safe(&place)? {
        return Ok(None);
    }
    for manager in Manager::ALL {
        let file = place.join(file_of(manager));
        let text = command_file(manager);
        if fs::read_to_string(&file).is_ok_and(|found| found == text) {
            continue;
        }
        let part = file.with_extension(format!("{}.part", std::process::id()));
        fs::write(&part, text)?;
        fs::rename(&part, &file)?;
    }
    Ok(Some(place))
}

#[cfg(any(not(unix), test))]
fn command_file(manager: Manager) -> String {
    format!("@\"%~dp0..\\bmuxjs.exe\" {} %*\r\n", manager.option())
}

/// The option that stands for the name by which a process was started: its first argument.
#[cfg(any(feature = "interrupt", all(test, unix)))]
pub fn option_of(program: &OsStr) -> Option<&'static str> {
    if is_node(program) {
        return Some(AS_NODE);
    }
    let name = Path::new(program).file_name()?;
    let mut all = Manager::ALL.into_iter();
    all.find(|manager| name == manager.name())
        .map(Manager::option)
}

/// Whether `program`, the first argument of a process, is the name `node`.
#[cfg(any(feature = "interrupt", all(test, unix)))]
pub fn is_node(program: &OsStr) -> bool {
    let name = Path::new(program).file_name().unwrap_or_default();
    // On Windows a shell leaves the ending out.
    let is = |other: &str| name.eq_ignore_ascii_case(other);
    name == NODE || cfg!(windows) && (is(NODE) || is("node"))
}

/// Whether a directory of `PATH` is one with such names, of this program or another version.
pub fn is_own_place(directory: &Path) -> bool {
    let names: PathBuf = PLACE.iter().collect();
    (directory.ends_with(NODE_PLACE) || directory.ends_with(MANAGERS_PLACE))
        && directory
            .ancestors()
            .nth(2)
            .is_some_and(|all| all.ends_with(names))
}

/// The link `name` in the directory of the program, or in the directory `inner` in there.
fn link_to(
    program: &Path,
    data: &Path,
    inner: Option<&str>,
    name: &str,
) -> io::Result<Option<PathBuf>> {
    let mut place = data.to_path_buf();
    if !is_safe(&place)? {
        return Ok(None);
    }
    // One for each program: there may be more, of other versions.
    let own = format!("{:016x}", number_of(program)?);
    let parts = PLACE.into_iter().chain([own.as_str()]);
    for part in parts.chain(inner) {
        place.push(part);
        if !is_safe(&place)? {
            return Ok(None);
        }
    }
    let link = place.join(name);
    if inner.is_some() {
        place.pop();
    }
    if let Some(leads_there) = leads_to(&link, program)? {
        return Ok(leads_there.then_some(link));
    }
    if let Some(all) = place.parent() {
        // That is only for order.
        let _ = remove_lost(all);
    }
    let made = make(program, &place, &link);
    // Another start may have been faster.
    if leads_to(&link, program)? == Some(true) {
        return Ok(Some(link));
    }
    match made {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(None),
    }
}

/// Makes a directory for the user alone. Whether only the user can write to it, also if it was
/// there.
fn is_safe(directory: &Path) -> io::Result<bool> {
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    match builder.create(directory) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // Not what a link leads to.
    let found = fs::symlink_metadata(directory)?;
    Ok(found.is_dir() && is_own(&found))
}

#[cfg(unix)]
fn is_own(found: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let user = rustix::process::geteuid().as_raw();
    is_private(found.mode(), found.uid(), found.gid(), user)
}

/// Whether only `user` can write to what has this mode, owner and group. Many systems give each
/// user a group of the same number that nobody else is in, and let groups write by default.
#[cfg(unix)]
const fn is_private(mode: u32, owner: u32, group: u32, user: u32) -> bool {
    owner == user && mode & 0o002 == 0 && (mode & 0o020 == 0 || group == user)
}

/// (There, the data of a user is in a directory that others cannot write to.)
#[cfg(not(unix))]
const fn is_own(_found: &Metadata) -> bool {
    true
}

/// Tells programs apart: their paths.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)] // As elsewhere.
fn number_of(program: &Path) -> io::Result<u64> {
    let mut hasher = DefaultHasher::new();
    program.hash(&mut hasher);
    Ok(hasher.finish())
}

/// The same, and what a new version in its place changes: a hard link stays with the old one.
#[cfg(not(unix))]
fn number_of(program: &Path) -> io::Result<u64> {
    let found = fs::metadata(program)?;
    let mut hasher = DefaultHasher::new();
    (program, found.len(), found.modified()?).hash(&mut hasher);
    Ok(hasher.finish())
}

/// Whether `link` leads to `program`; none if nothing is there.
#[cfg(unix)]
fn leads_to(link: &Path, program: &Path) -> io::Result<Option<bool>> {
    match fs::symlink_metadata(link) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => Ok(Some(
            found?.is_symlink() && fs::read_link(link)? == *program,
        )),
    }
}

#[cfg(not(unix))]
fn leads_to(link: &Path, program: &Path) -> io::Result<Option<bool>> {
    let found = match fs::symlink_metadata(link) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        found => found?,
    };
    let own = fs::metadata(program)?;
    let is_same =
        found.is_file() && found.len() == own.len() && found.modified()? == own.modified()?;
    Ok(Some(is_same))
}

/// Makes the link, at once or not at all. It replaces nothing.
#[cfg(unix)]
fn make(program: &Path, _place: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(program, link)
}

/// A hard link, as others need a right that users do not have. Next to it is written whose it is.
/// Where the data is on another volume than the program, it is a copy.
#[cfg(not(unix))]
fn make(program: &Path, place: &Path, link: &Path) -> io::Result<()> {
    fs::write(place.join(WHOSE), program.as_os_str().as_encoded_bytes())?;
    match fs::hard_link(program, link) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => copy(program, link),
        made => made,
    }
}

/// Makes a copy, at once or not at all.
#[cfg(any(not(unix), test))]
fn copy(program: &Path, link: &Path) -> io::Result<()> {
    let part = link.with_extension(format!("{}.part", std::process::id()));
    let copied = (|| {
        fs::copy(program, &part)?;
        // By that it is known again.
        let time = fs::metadata(program)?.modified()?;
        fs::File::options()
            .write(true)
            .open(&part)?
            .set_modified(time)?;
        fs::rename(&part, link)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&part);
    }
    copied
}

#[cfg(not(unix))]
const WHOSE: &str = "program";

/// Removes the links of programs that are gone, in the directory of all of them.
fn remove_lost(all: &Path) -> io::Result<()> {
    for one in fs::read_dir(all)? {
        let place = one?.path();
        let inner = [NODE_PLACE, MANAGERS_PLACE].map(|inner| place.join(inner));
        // Those of the managers are never there without one of these.
        let links = [place.join(NAME), inner[0].join(NODE)];
        // Without one, another start may be about to make it.
        if !links
            .iter()
            .any(|link| is_lost(&place, link).unwrap_or(false))
        {
            continue;
        }
        for link in &links {
            let _ = fs::remove_file(link);
        }
        #[cfg(not(unix))]
        let _ = fs::remove_file(place.join(WHOSE));
        for manager in Manager::ALL {
            let _ = fs::remove_file(inner[1].join(file_of(manager)));
        }
        // Only if nothing else is in them.
        for inner in &inner {
            let _ = fs::remove_dir(inner);
        }
        let _ = fs::remove_dir(&place);
    }
    Ok(())
}

/// Whether `link` is there, but not its program.
#[cfg(unix)]
fn is_lost(_place: &Path, link: &Path) -> io::Result<bool> {
    let is_link = fs::symlink_metadata(link)?.is_symlink();
    Ok(is_link && !link.try_exists()?)
}

#[cfg(not(unix))]
fn is_lost(place: &Path, link: &Path) -> io::Result<bool> {
    let program = PathBuf::from(fs::read_to_string(place.join(WHOSE))?);
    if !program.try_exists()? {
        return Ok(true);
    }
    Ok(leads_to(link, &program)? == Some(false))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let name = format!("bmux-js-name-{name}-{}", std::process::id());
            let path = bmux_test_tmp::root().join(name);
            fs::create_dir_all(path.join("data")).unwrap();
            fs::write(path.join("program"), "one").unwrap();
            let path = path.canonicalize().unwrap();
            fs::set_permissions(path.join("data"), fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }

        fn link(&self, program: &str) -> Option<PathBuf> {
            self.link_in(program, None)
        }

        fn link_in(&self, program: &str, inner: Option<&str>) -> Option<PathBuf> {
            let name = inner.map_or(NAME, |_| NODE);
            link_to(&self.0.join(program), &self.0.join("data"), inner, name)
                .ok()
                .flatten()
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn each_program_has_its_link_until_it_is_gone() {
        let all = Directory::new("each");
        let link = all.link("program").unwrap();
        assert!(link.ends_with(NAME), "{}", link.display());
        assert_eq!(fs::read_link(&link).unwrap(), all.0.join("program"));
        assert_eq!(all.link("program"), Some(link.clone()));
        for directory in link.ancestors().skip(1).take(3) {
            let mode = fs::metadata(directory).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
        }

        fs::write(all.0.join("other"), "two").unwrap();
        let other = all.link("other").unwrap();
        assert_ne!(other, link);
        assert!(link.exists());

        fs::remove_file(all.0.join("program")).unwrap();
        fs::write(all.0.join("third"), "three").unwrap();
        all.link("third").unwrap();
        assert!(!link.parent().unwrap().exists());
        assert!(other.exists());
    }

    #[test]
    fn node_is_alone_in_a_directory_for_path() {
        let all = Directory::new("node");
        let node = all.link_in("program", Some(NODE_PLACE)).unwrap();
        assert!(node.ends_with("bin/node"), "{}", node.display());
        assert_eq!(fs::read_link(&node).unwrap(), all.0.join("program"));
        let place = node.parent().unwrap();
        assert_eq!(fs::read_dir(place).unwrap().count(), 1);
        assert!(is_own_place(place) && is_node(node.as_os_str()));
        for other in ["/usr/bin", "/js/names/bin", "/js/names/x/lib", "bin", ""] {
            assert!(!is_own_place(Path::new(other)), "{other}");
        }
        assert!(is_node(OsStr::new("node")) && !is_node(OsStr::new("node2")));
        assert!(!is_node(OsStr::new("NODE")) && !is_node(OsStr::new("")));

        // Both links of a program go with it.
        let link = all.link("program").unwrap();
        assert_eq!(link.parent(), place.parent());
        let open = fs::Permissions::from_mode(0o707);
        fs::set_permissions(place, open).unwrap();
        assert_eq!(all.link_in("program", Some(NODE_PLACE)), None);
        fs::set_permissions(place, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(all.0.join("other"), "two").unwrap();
        fs::remove_file(all.0.join("program")).unwrap();
        all.link("other").unwrap();
        assert!(!link.parent().unwrap().exists());
    }

    #[test]
    fn managers_are_together_and_go_with_the_program() {
        let all = Directory::new("managers");
        let program = all.0.join("program");
        all.link("program").unwrap();
        let find = || managers_in(&program, &all.0.join("data")).unwrap();
        let place = find().unwrap();
        assert!(is_own_place(&place));
        assert_eq!(find(), Some(place.clone()));
        assert_eq!(fs::read_dir(&place).unwrap().count(), Manager::ALL.len());
        assert_eq!(fs::read_link(place.join("npx")).unwrap(), program);
        assert_eq!(
            option_of(place.join("npx").as_os_str()),
            Some(Manager::Npx.option())
        );
        assert_eq!(option_of(OsStr::new("node")), Some(AS_NODE));
        assert_eq!(option_of(OsStr::new("bmux-js")), None);
        let text = "@\"%~dp0..\\bmuxjs.exe\" --as-yarn %*\r\n";
        assert_eq!(command_file(Manager::Yarn), text);

        fs::write(all.0.join("other"), "two").unwrap();
        fs::remove_file(&program).unwrap();
        all.link("other").unwrap();
        assert!(!place.parent().unwrap().exists());
    }

    #[test]
    fn a_copy_is_whole_and_known_again() {
        let all = Directory::new("copy");
        let program = all.0.join("program");
        let link = all.0.join("node.exe");
        copy(&program, &link).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "one");
        let time = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        assert_eq!(time(&program), time(&link));
        assert!(copy(&all.0.join("none"), &link).is_err());
        assert_eq!(fs::read_dir(&all.0).unwrap().count(), 3);
    }

    #[test]
    fn only_the_user_and_the_own_group_may_write() {
        for (mode, owner, group, expected) in [
            (0o700, 1000, 1000, true),
            (0o755, 1000, 100, true),
            (0o775, 1000, 1000, true),
            (0o770, 1000, 1000, true),
            // A group with others in it.
            (0o775, 1000, 100, false),
            (0o770, 1000, 0, false),
            // Everybody.
            (0o777, 1000, 1000, false),
            (0o702, 1000, 1000, false),
            // Somebody else's, in any case.
            (0o700, 0, 0, false),
            (0o775, 0, 1000, false),
            (0o755, 1001, 1000, false),
        ] {
            // With the kind of the file, as the system tells it.
            let is_private = is_private(0o040_000 | mode, owner, group, 1000);
            assert_eq!(is_private, expected, "{mode:o} {owner} {group}");
        }
    }

    #[test]
    fn many_starts_at_once_agree() {
        let all = Directory::new("many");
        let links = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    let link = all.link("program");
                    links.lock().unwrap().push(link);
                });
            }
        });
        let links = links.into_inner().unwrap();
        assert_eq!(links.len(), 16);
        assert!(links[0].is_some());
        assert!(links.iter().all(|one| *one == links[0]), "{links:?}");
    }

    #[test]
    fn what_others_may_have_put_there_is_not_used() {
        // Something else has the name.
        let all = Directory::new("else");
        let link = all.link("program").unwrap();
        let other = all.0.join("other");
        fs::write(&other, "two").unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
        assert_eq!(all.link("program"), None);
        assert_eq!(fs::read_link(&link).unwrap(), other);
        fs::remove_file(&link).unwrap();
        fs::write(&link, "three").unwrap();
        assert_eq!(all.link("program"), None);
        assert_eq!(fs::read_to_string(&link).unwrap(), "three");
        fs::remove_file(&link).unwrap();
        assert_eq!(all.link("program"), Some(link.clone()));

        // Others can write to one of the directories.
        for directory in link.ancestors().skip(1).take(4) {
            let open = |mode| fs::set_permissions(directory, fs::Permissions::from_mode(mode));
            open(0o707).unwrap();
            assert_eq!(all.link("program"), None, "{}", directory.display());
            // As `umask 002` makes them: that depends on whose group it is.
            open(0o775).unwrap();
            let found = fs::metadata(directory).unwrap();
            let expected = (found.gid() == found.uid()).then(|| link.clone());
            assert_eq!(all.link("program"), expected, "{}", directory.display());
            open(0o755).unwrap();
            assert_eq!(all.link("program"), Some(link.clone()));
        }

        // One of them is a link itself.
        let names = all.0.join("data/js/names");
        fs::rename(&names, all.0.join("elsewhere")).unwrap();
        symlink(all.0.join("elsewhere"), &names).unwrap();
        assert_eq!(all.link("program"), None);

        // Nothing can be made.
        let nowhere = link_to(&other, &all.0.join("no/such"), None, NAME);
        assert_eq!(nowhere.ok().flatten(), None);
    }
}
