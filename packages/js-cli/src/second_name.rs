//! A second name for a program that runs scripts only as a command of it, as `bmux` does.
//!
//! Scripts start `process.execPath` with another script. For that there is a link to the program
//! in its data directory, called `bmuxjs`, and the program runs scripts when it is started by
//! that name (`script_name.rs` of `bmux_cli`).
//!
//! What is there is only used if nobody else can have put it there, and nothing is replaced.

use std::fs::{self, DirBuilder, Metadata};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};

const NAME: &str = if cfg!(windows) {
    "bmuxjs.exe"
} else {
    "bmuxjs"
};

/// The directory of all links, in the one of the program's data.
const PLACE: [&str; 2] = ["js", "names"];

/// The link to this program in the directory `data`, which is made if it is not there. None if
/// that is not possible, or not safe.
pub fn find(data: &Path) -> Option<PathBuf> {
    // Without links: this may be one, on macOS.
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    link_to(&program, data).ok().flatten()
}

fn link_to(program: &Path, data: &Path) -> io::Result<Option<PathBuf>> {
    let mut place = data.to_path_buf();
    if !is_safe(&place)? {
        return Ok(None);
    }
    // One for each program: there may be more, of other versions.
    let own = format!("{:016x}", number_of(program)?);
    for part in PLACE.into_iter().chain([own.as_str()]) {
        place.push(part);
        if !is_safe(&place)? {
            return Ok(None);
        }
    }
    let link = place.join(NAME);
    if let Some(leads_there) = leads_to(&link, program)? {
        return Ok(leads_there.then_some(link));
    }
    if let Some(all) = place.parent() {
        // That is only for order.
        let _ = remove_lost(all);
    }
    match make(program, &place, &link) {
        // Another start was faster.
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    Ok((leads_to(&link, program)? == Some(true)).then_some(link))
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
#[cfg(not(unix))]
fn make(program: &Path, place: &Path, link: &Path) -> io::Result<()> {
    fs::write(place.join(WHOSE), program.as_os_str().as_encoded_bytes())?;
    fs::hard_link(program, link)
}

#[cfg(not(unix))]
const WHOSE: &str = "program";

/// Removes the links of programs that are gone, in the directory of all of them.
fn remove_lost(all: &Path) -> io::Result<()> {
    for one in fs::read_dir(all)? {
        let place = one?.path();
        if is_lost(&place).unwrap_or(false) {
            let _ = fs::remove_file(place.join(NAME));
            #[cfg(not(unix))]
            let _ = fs::remove_file(place.join(WHOSE));
            // Only if nothing else is in it.
            let _ = fs::remove_dir(&place);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_lost(place: &Path) -> io::Result<bool> {
    let link = place.join(NAME);
    let is_link = fs::symlink_metadata(&link)?.is_symlink();
    Ok(is_link && !link.try_exists()?)
}

#[cfg(not(unix))]
fn is_lost(place: &Path) -> io::Result<bool> {
    let program = PathBuf::from(fs::read_to_string(place.join(WHOSE))?);
    Ok(!program.try_exists()? || leads_to(&place.join(NAME), &program)? != Some(true))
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
            link_to(&self.0.join(program), &self.0.join("data"))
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
        assert_eq!(link_to(&other, &all.0.join("no/such")).ok().flatten(), None);
    }
}
