//! What clicking a terminal hyperlink (OSC 8) does.
//!
//! The URI comes from whatever runs in the terminal, so it is untrusted. Web
//! and mail links open with the desktop's handler. A `file:` link opens only
//! when it names this machine (no host, `localhost` or this host's name; never
//! a network share, which on Windows would send this user's credentials to
//! it). A file the desktop would run when opened (an executable, an app
//! bundle, a script document) is revealed in the file manager instead.

use std::path::{Path, PathBuf};

/// What bterm does with a clicked link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkAction {
    /// Hand the URI to the desktop's handler.
    Open,
    /// Show this local file in the file manager without opening it.
    Reveal(PathBuf),
    /// Do nothing, for this reason.
    Refuse(&'static str),
}

/// Decide what clicking `uri` does.
pub(crate) fn link_action(uri: &str) -> LinkAction {
    let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
    if ["http", "https", "mailto", "ftp"]
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    {
        return LinkAction::Open;
    }
    if !scheme.eq_ignore_ascii_case("file") {
        return LinkAction::Refuse("only web, mail and file links open");
    }
    let Some(path) = local_file_path(&uri[scheme.len() + 1..], local_host_name().as_deref()) else {
        return LinkAction::Refuse("file links open only for files on this machine");
    };
    if runs_when_opened(&path) {
        LinkAction::Reveal(path)
    } else {
        LinkAction::Open
    }
}

/// The local path a `file:` URI (after the scheme) names, or `None` when it
/// names another host or a network share.
fn local_file_path(rest: &str, host_name: Option<&str>) -> Option<PathBuf> {
    // Drop any query or fragment: neither is part of the path.
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let path = if let Some(authority_and_path) = rest.strip_prefix("//") {
        let (host, path) = authority_and_path
            .find('/')
            .map_or((authority_and_path, ""), |index| {
                authority_and_path.split_at(index)
            });
        let host = percent_decode(host)?;
        if !host_is_local(&host, host_name) {
            return None;
        }
        path
    } else {
        rest
    };
    let decoded = percent_decode(path)?;
    // `file:////server/share` and back-slashed spellings are UNC paths.
    let unc = decoded.starts_with("//")
        || decoded.starts_with("\\\\")
        || decoded.starts_with("/\\")
        || decoded.starts_with("\\/");
    if decoded.is_empty() || unc || decoded.contains('\0') {
        return None;
    }
    // Windows drive paths are written `/C:/dir`.
    let bytes = decoded.as_bytes();
    let decoded = if cfg!(windows)
        && bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    let path = PathBuf::from(decoded);
    path.is_absolute().then_some(path)
}

fn host_is_local(host: &str, host_name: Option<&str>) -> bool {
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(name) = host_name.filter(|name| !name.is_empty()) else {
        return false;
    };
    let short = |name: &str| name.split('.').next().unwrap_or_default().to_owned();
    host.eq_ignore_ascii_case(name)
        || (!host.contains('.') && host.eq_ignore_ascii_case(&short(name)))
        || (!name.contains('.') && short(host).eq_ignore_ascii_case(name))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(unix)]
fn local_host_name() -> Option<String> {
    let mut buffer = [0_u8; 256];
    // SAFETY: the buffer is writable for its whole length; gethostname
    // NUL-terminates within it on success (the last byte stays zero).
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    String::from_utf8(buffer[..end].to_vec()).ok()
}

#[cfg(not(unix))]
fn local_host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// Extensions the desktop runs (or hands to an interpreter) when such a file
/// is opened, rather than showing it.
const RUNNABLE_EXTENSIONS: &[&str] = &[
    // macOS
    "app",
    "command",
    "tool",
    "terminal",
    "workflow",
    "action",
    "scpt",
    "applescript",
    "pkg",
    "mpkg",
    "fileloc",
    "webloc",
    "inetloc",
    // Windows
    "exe",
    "com",
    "bat",
    "cmd",
    "ps1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "msi",
    "msp",
    "scr",
    "pif",
    "lnk",
    "url",
    "hta",
    "cpl",
    "msc",
    "reg",
    "application",
    "appref-ms",
    // Linux desktops, and anywhere with a Java runtime
    "desktop",
    "appimage",
    "jar",
];

/// Whether opening `path` with the desktop's handler would run something.
fn runs_when_opened(path: &Path) -> bool {
    let runnable_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            RUNNABLE_EXTENSIONS
                .iter()
                .any(|runnable| extension.eq_ignore_ascii_case(runnable))
        });
    if runnable_extension {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Open `uri` with the desktop's handler, or reveal the file it names, without waiting for
/// either: looking at the file (on a stalled network mount, say) and starting the handler
/// can both take long, so another thread does it.
pub(crate) fn open_link(uri: &str) {
    let link = uri.to_owned();
    if let Err(error) = run_opener(move || match link_action(&link) {
        LinkAction::Refuse(reason) => {
            eprintln!("bterm: not opening link {link:?}: {reason}");
            None
        }
        LinkAction::Open => {
            let mut command = desktop_opener();
            command.arg(link);
            Some(command)
        }
        LinkAction::Reveal(path) => Some(reveal_command(&path)),
    }) {
        eprintln!("bterm: cannot open link: {error}");
    }
}

/// Run the command `choose` returns on a thread of its own, which waits for it: an opener
/// nobody waited for would stay a zombie until the window closes.
fn run_opener(
    choose: impl FnOnce() -> Option<std::process::Command> + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("bterm-open-link".into())
        .spawn(move || {
            let Some(mut command) = choose() else {
                return;
            };
            bterm_native_renderer::drivers::own_environment(&mut command);
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match command.status() {
                Ok(status) if status.success() => {}
                // Explorer exits with 1 however it went.
                Ok(_) if cfg!(windows) => {}
                Ok(status) => eprintln!("bterm: the desktop could not open a link ({status})"),
                Err(error) => eprintln!("bterm: cannot open link: {error}"),
            }
        })
}

fn desktop_opener() -> std::process::Command {
    if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        std::process::Command::new("xdg-open")
    }
}

/// Show `path` selected in the file manager. Linux has no portable "select"
/// request, so its folder opens instead.
fn reveal_command(path: &Path) -> std::process::Command {
    if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg("-R").arg(path);
        command
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("explorer");
        let mut argument = std::ffi::OsString::from("/select,");
        argument.push(path);
        command.arg(argument);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(path.parent().unwrap_or_else(|| Path::new("/")));
        command
    }
}

/// The plain-text URL (`https://…`, `http://…`, `file://…`, `mailto:…`, `ftp://…`) in `text`
/// covering character `column`, if any: what a ctrl-click (cmd-click) on text a program
/// printed without an OSC 8 link opens. It ends at whitespace, quotes and angle brackets, and
/// loses trailing punctuation (`.`, `,`, `:`, `;`, `!`, `?`) and closing brackets it does not
/// open (`(see https://a.b/c)`).
pub(crate) fn plain_url_at(text: &[char], column: usize) -> Option<String> {
    const SCHEMES: [&str; 5] = ["https://", "http://", "file://", "ftp://", "mailto:"];
    let ends = |character: char| {
        character.is_whitespace() || matches!(character, '"' | '\'' | '<' | '>' | '`' | '\0')
    };
    if column >= text.len() || ends(text[column]) {
        return None;
    }
    let mut start = column;
    while start > 0 && !ends(text[start - 1]) {
        start -= 1;
    }
    let mut end = column + 1;
    while end < text.len() && !ends(text[end]) {
        end += 1;
    }
    let word: String = text[start..end].iter().collect();
    // The URL may start inside the word (`(https://…`, `url=https://…`).
    let (offset, scheme) = SCHEMES
        .iter()
        .filter_map(|scheme| {
            word.to_ascii_lowercase()
                .find(scheme)
                .map(|offset| (offset, *scheme))
        })
        .min_by_key(|(offset, _)| *offset)?;
    let offset_chars = word[..offset].chars().count();
    let mut url: Vec<char> = word[offset..].chars().collect();
    while let Some(&last) = url.last() {
        let unbalanced = |open: char, close: char| {
            last == close
                && url.iter().filter(|&&c| c == close).count()
                    > url.iter().filter(|&&c| c == open).count()
        };
        if matches!(last, '.' | ',' | ':' | ';' | '!' | '?')
            || unbalanced('(', ')')
            || unbalanced('[', ']')
            || unbalanced('{', '}')
        {
            url.pop();
        } else {
            break;
        }
    }
    let url_start = start + offset_chars;
    let url_end = url_start + url.len();
    let url: String = url.into_iter().collect();
    (url.len() > scheme.len() && (url_start..url_end).contains(&column)).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_and_mail_links_open_other_schemes_do_not() {
        for uri in ["https://example.com", "HTTP://x", "mailto:a@b", "ftp://x"] {
            assert_eq!(link_action(uri), LinkAction::Open, "{uri}");
        }
        for uri in [
            "javascript:alert(1)",
            "smb://server/share",
            "x-terminal:run",
            "nocolon",
        ] {
            assert!(matches!(link_action(uri), LinkAction::Refuse(_)), "{uri}");
        }
    }

    #[test]
    fn file_links_must_name_this_machine() {
        use crate::runtime_paths::rooted;

        let name = Some("workstation.example.org");
        // Windows' files are on a drive, which their links name like a directory.
        let drive = |rest: &str| {
            if cfg!(windows) {
                rest.replace("/tmp/", "/C:/tmp/")
            } else {
                rest.to_owned()
            }
        };
        let path = |rest: &str| local_file_path(&drive(rest), name);
        assert_eq!(path("///tmp/a"), Some(rooted("/tmp/a")));
        assert_eq!(path("/tmp/a"), Some(rooted("/tmp/a")));
        assert_eq!(path("//localhost/tmp/a"), Some(rooted("/tmp/a")));
        assert_eq!(path("//LOCALHOST/tmp/a"), Some(rooted("/tmp/a")));
        assert_eq!(
            path("//workstation.example.org/tmp/a"),
            Some(rooted("/tmp/a"))
        );
        assert_eq!(path("//workstation/tmp/a"), Some(rooted("/tmp/a")));
        assert_eq!(path("///tmp/a%20b?x#y"), Some(rooted("/tmp/a b")));
        assert_eq!(path("//evil.example.com/tmp/a"), None);
        assert_eq!(path("//attacker/share/a"), None);
        assert_eq!(local_file_path(&drive("//workstation/tmp/a"), None), None);
        // UNC spellings, however encoded.
        assert_eq!(path("////server/share/a"), None);
        assert_eq!(path("///%2Fserver/share"), None);
        assert_eq!(path("///%5C%5Cserver%5Cshare"), None);
        assert_eq!(path("//localhost//server/share"), None);
        // Malformed escapes and relative paths.
        assert_eq!(path("///tmp/%zz"), None);
        assert_eq!(path("relative/a"), None);
    }

    /// The caller never runs the decision, which may stat a slow file, and the opener is
    /// waited for.
    #[cfg(target_os = "linux")]
    #[test]
    fn openers_are_chosen_and_reaped_off_the_calling_thread() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let recorded = root.path().join("pid");
        let output = recorded.clone();
        let caller = std::thread::current().id();
        run_opener(move || {
            assert_ne!(std::thread::current().id(), caller);
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo $$ > \"$0\""]).arg(output);
            Some(command)
        })
        .unwrap()
        .join()
        .unwrap();
        let pid = std::fs::read_to_string(recorded).unwrap();
        assert!(!Path::new("/proc").join(pid.trim()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn executables_are_revealed_not_opened() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!(
            "bterm-links-{}",
            switchy_uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let document = root.join("notes.txt");
        std::fs::write(&document, "hello").unwrap();
        let program = root.join("program");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = root.join("Thing.app");
        std::fs::create_dir_all(&bundle).unwrap();
        let uri = |path: &Path| format!("file://{}", path.display());
        assert_eq!(link_action(&uri(&document)), LinkAction::Open);
        assert_eq!(link_action(&uri(&root)), LinkAction::Open);
        assert_eq!(
            link_action(&uri(&program)),
            LinkAction::Reveal(program.clone())
        );
        assert_eq!(
            link_action(&uri(&bundle)),
            LinkAction::Reveal(bundle.clone())
        );
        assert!(matches!(
            link_action("file://other-host.invalid/etc/hosts"),
            LinkAction::Refuse(_)
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn plain_urls_are_found_under_the_pointer_without_trailing_punctuation() {
        let line: Vec<char> = "see (https://example.com/a_(b)?q=1), or mailto:me@x.org."
            .chars()
            .collect();
        let at = |needle: &str| {
            let byte = "see (https://example.com/a_(b)?q=1), or mailto:me@x.org."
                .find(needle)
                .unwrap();
            "see (https://example.com/a_(b)?q=1), or mailto:me@x.org."[..byte]
                .chars()
                .count()
        };
        assert_eq!(
            super::plain_url_at(&line, at("example")).as_deref(),
            Some("https://example.com/a_(b)?q=1")
        );
        assert_eq!(
            super::plain_url_at(&line, at("me@")).as_deref(),
            Some("mailto:me@x.org")
        );
        assert_eq!(super::plain_url_at(&line, at("see")), None);
        assert_eq!(
            super::plain_url_at(&line, at("(https")),
            None,
            "before the URL"
        );
        assert_eq!(
            super::plain_url_at(&"https://".chars().collect::<Vec<_>>(), 2),
            None
        );
    }
}
