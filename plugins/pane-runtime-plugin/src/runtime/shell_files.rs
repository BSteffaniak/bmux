//! The startup files bmux gives the shells of its panes.
//!
//! They are the same for every pane (what differs is in the pane's environment, such as
//! `BMUX_SHELL_MARKER`), so there is one directory for each version of them, named by their
//! contents. All panes and servers with that version and state directory share it. A shell may read it long after
//! its pane and server ended: a tmux started in the pane starts shells with the environment it
//! was given. So nothing is removed when a pane ends, and nothing needs to be.
use bmux_error::{Context as _, Result};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The parent directory of all versions' directories.
const ROOT_NAME: &str = "shell-integration";
const SHARE: &str = "nested-share";
const ZSH: &str = "zsh";

/// The installed files.
#[derive(Debug, Clone)]
pub(super) struct ShellFiles {
    directory: PathBuf,
}

impl ShellFiles {
    /// Make sure that this version's files are in their directory in `root`. Files that are
    /// missing or changed are replaced.
    ///
    /// # Errors
    /// When they cannot be written.
    pub(super) fn install(root: &Path) -> Result<Self> {
        // Shells are told these paths, and a directory has to exist to be told in another way.
        switchy_fs::sync::create_dir_all(root)
            .with_context(|| format!("failed creating {}", root.display()))?;
        let root = &crate::platform::files::path_for_programs(root);
        let files = Self {
            directory: root.join(version(root)),
        };
        for (path, contents) in contents(&files.nested_share()) {
            install_file(&files.directory.join(path), &contents)?;
        }
        Ok(files)
    }

    pub(super) fn bash_rcfile(&self) -> PathBuf {
        self.directory.join("bash/bmux.bashrc")
    }

    /// The `ZDOTDIR` of a Zsh.
    pub(super) fn zsh_directory(&self) -> PathBuf {
        self.directory.join(ZSH)
    }

    pub(super) fn fish_script(&self) -> PathBuf {
        self.directory.join("fish/bmux.fish")
    }

    pub(super) fn nu_config(&self) -> PathBuf {
        self.directory.join("nu/config.nu")
    }

    /// The data directory through which Fish and Nushell below the pane's shell find their
    /// hooks.
    pub(super) fn nested_share(&self) -> PathBuf {
        self.directory.join(SHARE)
    }
}

/// Every file, by its path in the version's directory, for a nested share at `share`.
fn contents(share: &Path) -> [(String, String); 9] {
    [
        (
            "bash/bmux.bashrc".into(),
            super::shell_integration_bash_rcfile().into(),
        ),
        (
            format!("{ZSH}/.zshenv"),
            super::shell_integration_zsh_env().into(),
        ),
        (
            format!("{ZSH}/.zshrc"),
            super::shell_integration_zsh_rc().into(),
        ),
        (
            "fish/bmux.fish".into(),
            super::shell_integration_fish_script().into(),
        ),
        (
            "nu/config.nu".into(),
            super::shell_integration_nu_config().into(),
        ),
        (
            format!("{SHARE}/{}", super::NESTED_NU_JOB_CALLBACK),
            super::shell_integration_nested_nu_job_callback().into(),
        ),
        (
            format!("{SHARE}/{}", super::NESTED_NU_FOREGROUND_CALLBACK),
            super::shell_integration_nested_nu_foreground_callback().into(),
        ),
        // The hooks last: they load one of the callbacks.
        (
            format!("{SHARE}/nushell/vendor/autoload/bmux.nu"),
            super::shell_integration_nested_nu(share),
        ),
        (
            format!("{SHARE}/fish/vendor_conf.d/bmux.fish"),
            NESTED_FISH_HOOKS.into(),
        ),
    ]
}

/// Loads the hooks of a Fish below the pane's shell.
const NESTED_FISH_HOOKS: &str = r#"if status is-interactive; and set -q BMUX_SHELL_CALLBACK; and set -q APPLICATION_RESURRECTION_HOST; and test -x "$BMUX_SHELL_CALLBACK"
  # `sh` turns into the callback. Fish itself would say when that cannot start.
  /bin/sh -c 'exec "$0" __shell-integration fish' "$BMUX_SHELL_CALLBACK" 2>/dev/null | source
end
"#;

/// Names this version of the files by their contents in `root`. One of them holds its own path,
/// so servers that reach one directory by different paths have different versions: each would
/// replace the other's, with a path that may be gone before its own.
fn version(root: &Path) -> String {
    let mut bytes = Vec::new();
    for (path, contents) in contents(root) {
        for part in [path, contents] {
            bytes.extend((part.len() as u64).to_le_bytes());
            bytes.extend(part.into_bytes());
        }
    }
    let mut name = String::new();
    for byte in &switchy_digest::sha256(bytes)[..16] {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

/// Whether `directory` is what [`ShellFiles`] of any version calls `name`
/// (`…/shell-integration/<version>/<name>`).
fn is_installed(directory: &Path, name: &str) -> bool {
    directory.file_name() == Some(std::ffi::OsStr::new(name))
        && directory
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            == Some(std::ffi::OsStr::new(ROOT_NAME))
}

/// Whether `directory` is the nested share of a pane of any bmux.
pub(super) fn is_nested_share(directory: &Path) -> bool {
    is_installed(directory, SHARE)
}

/// Whether `directory` is the `ZDOTDIR` of a pane of any bmux.
pub(super) fn is_zsh_directory(directory: &Path) -> bool {
    is_installed(directory, ZSH)
}

/// Put `contents` at `path`, unless they are there. Shells may be reading the file, and other
/// servers installing it, so it is only ever replaced as a whole.
fn install_file(path: &Path, contents: &str) -> Result<()> {
    let installed = || switchy_fs::sync::read_to_string(path).is_ok_and(|found| found == contents);
    if installed() {
        return Ok(());
    }
    let directory = path.parent().context("a shell file has a directory")?;
    switchy_fs::sync::create_dir_all(directory)
        .with_context(|| format!("failed creating {}", directory.display()))?;
    crate::platform::files::restrict_directory(directory)?;
    // Shells read files by their extension, so none reads this one.
    let staging = directory.join(format!(".{}.tmp", crate::ids::new_uuid().simple()));
    // Not synced: after a power cut that lost its contents, the next pane replaces it.
    let written = switchy_fs::sync::write(&staging, contents)
        .and_then(|()| switchy_fs::sync::rename(&staging, path));
    if let Err(error) = written {
        let _ = switchy_fs::sync::remove_file(&staging);
        // Windows does not replace a file that is open: another server may have been first.
        if !installed() {
            return Err(error)
                .with_context(|| format!("failed writing shell file {}", path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::process::Command;

    fn temporary() -> (switchy_fs::standard::temp_dir::TempDir, PathBuf) {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        (directory, root)
    }

    /// Every file below `directory`, in order.
    fn files_below(directory: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_below(&path));
            } else {
                found.push(path);
            }
        }
        found.sort();
        found
    }

    #[test]
    fn panes_share_one_directory_that_is_repaired() {
        let (_directory, root) = temporary();
        let root = root.join(ROOT_NAME);
        let first = ShellFiles::install(&root).unwrap();
        let installed = files_below(&root);
        assert_eq!(installed.len(), contents(Path::new("")).len());
        // Shells may be reading it: it is replaced, not written to.
        let rcfile = first.bash_rcfile();
        let old = root.join("old");
        std::fs::hard_link(&rcfile, &old).unwrap();
        std::fs::write(&rcfile, "changed").unwrap();
        let second = ShellFiles::install(&root).unwrap();
        assert_eq!(second.directory, first.directory);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "changed");
        assert_ne!(std::fs::read_to_string(&rcfile).unwrap(), "changed");
        std::fs::remove_file(old).unwrap();
        assert_eq!(files_below(&root), installed);
        // Someone removes it while the server runs.
        std::fs::remove_dir_all(&root).unwrap();
        ShellFiles::install(&root).unwrap();
        assert_eq!(files_below(&root), installed);
        assert!(is_nested_share(&first.nested_share()));
        assert!(is_zsh_directory(&first.zsh_directory()));
        assert!(!is_zsh_directory(Path::new("/home/user/zsh")));
    }

    /// Two state directories that are links to one place: neither server's hooks name the
    /// other's path, which can go away before its own.
    #[cfg(unix)]
    #[test]
    fn servers_that_reach_one_directory_by_two_paths_keep_their_own_hooks() {
        let (_directory, root) = temporary();
        let place = root.join("place");
        std::fs::create_dir(&place).unwrap();
        let links = ["one", "two"].map(|name| {
            let link = root.join(name);
            std::os::unix::fs::symlink(&place, &link).unwrap();
            link
        });
        let installed = links.map(|link| (ShellFiles::install(&link).unwrap(), link));
        for (files, link) in &installed {
            let hooks = files.nested_share().join("nushell/vendor/autoload/bmux.nu");
            let hooks = std::fs::read_to_string(hooks).unwrap();
            assert!(hooks.contains(link.to_str().unwrap()), "{hooks}");
        }
    }

    /// Only the hooks of a nested Nushell say where the files are; the others are the same
    /// everywhere, for every server.
    #[test]
    fn only_nushells_hooks_depend_on_the_place() {
        let places = [contents(Path::new("/one")), contents(Path::new("/two"))];
        let [one, two] = &places;
        let differ: Vec<_> = one
            .iter()
            .zip(two)
            .filter(|(one, two)| one != two)
            .map(|((path, _), _)| path.as_str())
            .collect();
        assert_eq!(differ, ["nested-share/nushell/vendor/autoload/bmux.nu"]);
    }

    /// The shells of MSYS2 and Git for Windows lose the separators of a verbatim path.
    #[cfg(windows)]
    #[test]
    fn shells_are_told_no_verbatim_path() {
        let (_directory, root) = temporary();
        assert!(root.to_str().unwrap().starts_with(r"\\?\"), "{root:?}");
        let files = ShellFiles::install(&root.join("state")).unwrap();
        let told = files.bash_rcfile();
        assert!(!told.to_str().unwrap().contains('?'), "{told:?}");
        assert_eq!(
            std::fs::read_to_string(&told).unwrap(),
            super::super::shell_integration_bash_rcfile()
        );
    }

    #[test]
    fn servers_that_install_at_once_never_show_part_of_a_file() {
        let (_directory, root) = temporary();
        let expected = super::super::shell_integration_bash_rcfile();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let files = ShellFiles::install(&root).unwrap();
                        let found = std::fs::read_to_string(files.bash_rcfile()).unwrap();
                        assert_eq!(found, expected);
                    }
                });
            }
        });
    }

    // Runs fish from PATH.
    #[cfg(unix)]
    #[test]
    fn fish_loads_and_saves_the_users_own_configuration() {
        let (_directory, root) = temporary();
        // A path that has to be quoted.
        let state = root.join("it's");
        let files = ShellFiles::install(&state).unwrap();
        let installed = files_below(&state);
        let config = root.join("config/fish");
        for (file, contents) in [
            ("config.fish", "set -g from_config 1"),
            ("conf.d/own.fish", "set -g from_conf_d 2"),
            ("functions/own.fish", "function own; echo 3; end"),
        ] {
            let file = config.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
        }
        let mut command = bmux_pty::SpawnCommand::new("fish");
        assert!(super::super::configure_shell_integration_command(
            &mut command,
            "fish",
            &files
        ));
        let output = Command::new("fish")
            .args(&command.argv()[1..])
            .arg("-c")
            .arg(
                "set -U saved 4; echo $from_config$from_conf_d(own)$saved; \
                 echo $XDG_CONFIG_HOME; emit fish_prompt",
            )
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("BMUX_SHELL_MARKER", "this-pane")
            .env_remove("BMUX_ROOT_SHELL_PID")
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let expected = format!("1234\n{}\n", root.join("config").display());
        assert!(text.contains(&expected), "{text:?} {:?}", output.stderr);
        assert!(
            text.contains("\x1b]633;bmux;this-pane;prompt;"),
            "{text:?}"
        );
        assert!(config.join("fish_variables").exists());
        assert_eq!(files_below(&state), installed);
    }

    /// The user's files see the user's `ZDOTDIR`, even one they choose themselves, while shells
    /// below find bmux's. The user's files save nothing beside bmux's. (The system's, which Zsh
    /// runs before any of the user's, may keep a completion cache there.)
    // Runs zsh from PATH, where there is one.
    #[cfg(unix)]
    #[test]
    fn zsh_startup_files_see_their_own_directory() {
        if Command::new("zsh").arg("--version").output().is_err() {
            eprintln!("skipped: no zsh here");
            return;
        }
        for chosen in [false, true] {
            let (_directory, root) = temporary();
            let state = root.join("state");
            let files = ShellFiles::install(&state).unwrap();
            let installed = files_below(&state);
            let own = if chosen {
                root.join("own")
            } else {
                root.clone()
            };
            std::fs::create_dir_all(&own).unwrap();
            let zshenv = if chosen {
                "ZDOTDIR=\"$HOME/own\""
            } else {
                "seen_env=\"${ZDOTDIR-unset}\""
            };
            std::fs::write(root.join(".zshenv"), zshenv).unwrap();
            std::fs::write(
                own.join(".zshrc"),
                "print -r -- \"rc=${ZDOTDIR-unset} env=${seen_env-}\"\n\
                 print dump >\"${ZDOTDIR:-$HOME}/.zcompdump\"\n",
            )
            .unwrap();
            let output = Command::new("zsh")
                // Without the system's startup files.
                .args(["-d", "-i", "-c"])
                .arg(
                    "print -r -- \"after=$ZDOTDIR\"; __bmux_emit_prompt /tmp; \
                     zsh -d -i -c 'print -r -- \"nested=$ZDOTDIR\"'",
                )
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &root)
                .env("ZDOTDIR", files.zsh_directory())
                .env("BMUX_SHELL_MARKER", "this-pane")
                .output()
                .unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            let seen = if chosen {
                format!("rc={} env=", own.display())
            } else {
                "rc=unset env=unset".into()
            };
            assert_eq!(
                text.matches(&seen).count(),
                2,
                "{text:?} {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            for name in ["after", "nested"] {
                let expected = format!("{name}={}\n", files.zsh_directory().display());
                assert!(text.contains(&expected), "{text:?}");
            }
            assert!(
                text.contains("\x1b]633;bmux;this-pane;prompt;"),
                "{text:?}"
            );
            assert!(own.join(".zcompdump").exists());
            assert_eq!(files_below(&state), installed);
        }
    }
}
