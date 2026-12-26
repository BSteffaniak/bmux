//! The commands of packages, in the `.bin` beside them.

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::error::{Result, io};
use crate::names::windows_differs;

/// A command and the file of the package that it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub file: String,
}

/// The commands that `bin` of a package names. Whatever it says, names have no slash, and files
/// are in the package.
pub fn commands(package: &str, bin: Option<&Value>) -> Vec<Command> {
    let all: Vec<(String, &str)> = match bin {
        Some(Value::String(file)) => vec![(package.to_string(), file)],
        Some(Value::Array(files)) => {
            let files = files.iter().filter_map(Value::as_str);
            files.map(|file| (file.to_string(), file)).collect()
        }
        Some(Value::Object(files)) => {
            let files = files.iter();
            files
                .filter_map(|(name, file)| Some((name.clone(), file.as_str()?)))
                .collect()
        }
        _ => Vec::new(),
    };
    let command = |(name, file): (String, &str)| {
        let name = name.rsplit(['/', '\\', ':']).next()?.to_string();
        let mut parts: Vec<&str> = Vec::new();
        for part in file.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part),
            }
        }
        let is_good = !matches!(name.as_str(), "" | "." | "..") && !windows_differs(&name);
        let file = parts.join("/");
        (is_good && !file.is_empty() && !file.contains('\0')).then_some(Command { name, file })
    };
    all.into_iter().filter_map(command).collect()
}

/// Makes a command in the `.bin` of `around` that runs a file of the `package` in there. The first
/// package that has a name keeps it. `false` if there is no such file, if links lead it out of the
/// package or of the `project` whose own package it is, or if it cannot be started from Windows.
///
/// # Errors
///
/// * A file cannot be written.
pub fn link(
    around: &Path,
    command: &Command,
    package: &str,
    project: Option<&Path>,
) -> Result<bool> {
    let folder = around.join(package);
    start(
        &around.join(".bin"),
        command,
        &folder,
        &format!("../{package}"),
        project,
    )
}

/// Makes a command in `directory` that runs a file of the package in `folder`, which is `from`
/// from there. As [`link`].
///
/// # Errors
///
/// * A file cannot be written.
pub fn start(
    directory: &Path,
    command: &Command,
    folder: &Path,
    from: &str,
    project: Option<&Path>,
) -> Result<bool> {
    let to = directory.join(&command.name);
    let Ok(target) = fs::canonicalize(folder.join(&command.file)) else {
        return Ok(false);
    };
    let within = fs::canonicalize(project.unwrap_or(folder)).map_err(io("find", folder))?;
    if to.symlink_metadata().is_ok() || !target.is_file() || !target.starts_with(within) {
        return Ok(false);
    }
    fs::create_dir_all(directory).map_err(io("create", directory))?;
    if project.is_none() {
        without_carriage_return(&target)?;
    }
    let from = format!("{from}/{}", command.file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = target
            .metadata()
            .map_err(io("read", &target))?
            .permissions()
            .mode();
        // Whoever may read it may run it.
        let mode = mode | (mode & 0o444) >> 2;
        fs::set_permissions(&target, fs::Permissions::from_mode(mode))
            .map_err(io("change", &target))?;
        std::os::unix::fs::symlink(&from, &to).map_err(io("create", &to))?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let start = fs::read(&target).map_err(io("read", &target))?;
        let line = start.split(|b| *b == b'\n').next().unwrap_or_default();
        let Some(files) = windows::starters(&String::from_utf8_lossy(line), &from) else {
            return Ok(false);
        };
        for (ending, text) in files {
            let path = directory.join(format!("{}{ending}", command.name));
            fs::write(&path, text).map_err(io("write", &path))?;
        }
        Ok(true)
    }
}

/// Deletes a command that [`link`] made for `package`, unless another package has its name.
///
/// # Errors
///
/// * A file cannot be deleted.
pub fn unlink(around: &Path, command: &Command, package: &str) -> Result<()> {
    let to = around.join(".bin").join(&command.name);
    let from = format!("../{package}/{}", command.file);
    #[cfg(unix)]
    let (is_it, endings) = (
        fs::read_link(&to).is_ok_and(|to| to == Path::new(&from)),
        [""],
    );
    #[cfg(not(unix))]
    let (is_it, endings) = (
        fs::read_to_string(&to).is_ok_and(|text| text.contains(&format!("/{from}\""))),
        ["", ".cmd", ".ps1"],
    );
    if is_it {
        for ending in endings {
            let path = to.with_file_name(format!("{}{ending}", command.name));
            fs::remove_file(&path).map_err(io("delete", &path))?;
        }
    }
    Ok(())
}

/// A `#!` line that ends as on Windows starts nothing elsewhere.
fn without_carriage_return(path: &Path) -> Result<()> {
    let bytes = fs::read(path).map_err(io("read", path))?;
    let end = bytes.iter().position(|b| *b == b'\n');
    if let Some(end) = end.filter(|end| bytes.starts_with(b"#!") && bytes[..*end].ends_with(b"\r"))
    {
        let fixed = [&bytes[..end - 1], &bytes[end..]].concat();
        fs::write(path, fixed).map_err(io("write", path))?;
    }
    Ok(())
}

/// The files that start a command where there are no links and no `#!` lines.
#[cfg(any(windows, test))]
mod windows {
    /// The program and its arguments of a `#!` line; `None` if it is one that cannot be written
    /// into a batch file as it is.
    fn program(line: &str) -> Option<Vec<&str>> {
        let is_plain = |word: &&str| {
            let mut bytes = word.bytes();
            bytes.all(|b| b.is_ascii_alphanumeric() || b"-_./=:,@+".contains(&b))
        };
        let mut words: Vec<&str> = line.strip_prefix("#!")?.split_whitespace().collect();
        if words.first() == Some(&"/usr/bin/env") {
            words.remove(0);
            if words.first() == Some(&"-S") {
                words.remove(0);
            }
        }
        let is_command = words
            .first()
            .is_some_and(|word| !word.contains('=') && !word.starts_with('-'));
        (is_command && words.iter().all(is_plain)).then_some(words)
    }

    /// The endings and texts of the files: for `sh`, `cmd` and PowerShell. `file` is where the
    /// program's file is, from theirs. `None` if there is no way to write them safely.
    pub fn starters(line: &str, file: &str) -> Option<[(&'static str, String); 3]> {
        if file.contains(|c: char| c.is_control() || "\"%$`!'".contains(c)) {
            return None;
        }
        let line = line.trim_end();
        let words = if line.starts_with("#!") {
            program(line)?
        } else {
            Vec::new()
        };
        let sh = words.join(" ");
        let backslashes = file.replace('/', "\\");
        // A path of Unix is none here: its last part is looked up as a command.
        let command = words
            .first()
            .map_or("", |word| word.rsplit('/').next().unwrap_or(word));
        let rest = words.get(1..).unwrap_or_default().join(" ");
        Some([
            (
                "",
                format!(
                    "#!/bin/sh\nhere=$(dirname \"$(echo \"$0\" | tr '\\\\' /)\")\n\
                     case $(uname) in\n*CYGWIN* | *MINGW* | *MSYS*)\n    \
                     command -v cygpath >/dev/null 2>&1 && here=$(cygpath -w \"$here\") ;;\nesac\n\
                     exec {sh} \"$here/{file}\" \"$@\"\n"
                ),
            ),
            (
                ".cmd",
                format!("@ECHO off\r\nSETLOCAL\r\n{command} {rest} \"%~dp0{backslashes}\" %*\r\n"),
            ),
            (
                ".ps1",
                format!(
                    "#!/usr/bin/env pwsh\n$file = Join-Path $PSScriptRoot '{file}'\n\
                     if ($MyInvocation.ExpectingInput) {{ $input | & {command} {rest} $file $args }}\n\
                     else {{ & {command} {rest} $file $args }}\nexit $LASTEXITCODE\n"
                ),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::link;
    use super::{Command, commands, windows::starters};
    #[cfg(unix)]
    use crate::testing::{Directory, tree};
    use serde_json::json;

    fn command(name: &str, file: &str) -> Command {
        let (name, file) = (name.to_string(), file.to_string());
        Command { name, file }
    }

    #[test]
    fn commands_stay_in_their_package() {
        let of = |bin| commands("@s/tool", Some(&bin));
        assert_eq!(of(json!("./cli.js")), [command("tool", "cli.js")]);
        assert_eq!(
            of(json!(["bin/a", "b.js"])),
            [command("a", "bin/a"), command("b.js", "b.js")]
        );
        let all = json!({"../../x": "../../../etc/a", "c:\\y": "a\\..\\b", "z": 5, "/": "a", "w": "/", "con": "a", "..": "a"});
        assert_eq!(of(all), [command("x", "etc/a"), command("y", "b")]);
        assert_eq!(commands("a", None), []);
    }

    #[cfg(unix)]
    #[test]
    fn commands_are_links_that_can_be_run() {
        let directory = Directory::new();
        directory.write(&[
            ("a/cli.js", "#!/usr/bin/env node\r\n1\r\n"),
            ("b/cli.js", ""),
        ]);
        let around = directory.path("");
        assert!(link(&around, &command("x", "cli.js"), "a", None).unwrap());
        assert!(!link(&around, &command("x", "cli.js"), "b", None).unwrap());
        assert!(!link(&around, &command("none", "none.js"), "b", None).unwrap());
        let expected = [
            ".bin/",
            ".bin/x>../a/cli.js",
            "a/",
            "a/cli.js*",
            "b/",
            "b/cli.js",
        ];
        assert_eq!(tree(&directory.path("")), expected);
        let text = std::fs::read_to_string(directory.path("a/cli.js")).unwrap();
        assert_eq!(text, "#!/usr/bin/env node\n1\r\n");
    }

    #[test]
    fn windows_gets_files_that_start_them() {
        let [sh, cmd, ps1] =
            starters("#!/usr/bin/env -S node --no-warnings\r", "../a/cli.js").unwrap();
        assert!(
            sh.1.contains("exec node --no-warnings \"$here/../a/cli.js\" \"$@\"\n"),
            "{}",
            sh.1
        );
        assert!(
            cmd.1
                .contains("\r\nnode --no-warnings \"%~dp0..\\a\\cli.js\" %*\r\n"),
            "{}",
            cmd.1
        );
        assert!(
            ps1.1.contains("& node --no-warnings $file $args"),
            "{}",
            ps1.1
        );
        let [_, cmd, _] = starters("MZ", "../a/tool.exe").unwrap();
        assert!(cmd.1.contains("\"%~dp0..\\a\\tool.exe\" %*"), "{}", cmd.1);
        for line in [
            "#!/bin/sh & calc",
            "#!node %PATH%",
            "#!",
            "#!/usr/bin/env A=1 node",
            "#!\"a\"",
        ] {
            assert!(starters(line, "../a/b").is_none(), "{line}");
        }
        assert!(starters("#!node", "../a/$(calc)").is_none());
    }
}
