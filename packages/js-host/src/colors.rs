//! How many colors a terminal shows, going by the environment. The names and their order are
//! those of Node's `lib/internal/tty.js` (MIT licensed, © Node.js contributors).

/// Bits of a color: 1 (none), 4, 8 or 24.
pub type Depth = u32;

/// Terminals by the whole name in `TERM`.
const TERMS: &[(&str, Depth)] = &[
    ("eterm", 4),
    ("cons25", 4),
    ("console", 4),
    ("cygwin", 4),
    ("dtterm", 4),
    ("gnome", 4),
    ("hurd", 4),
    ("jfbterm", 4),
    ("konsole", 4),
    ("kterm", 4),
    ("mlterm", 4),
    ("mosh", 24),
    ("putty", 4),
    ("st", 4),
    ("rxvt-unicode-24bit", 24),
    ("terminator", 24),
    ("xterm-kitty", 24),
];
/// What is in the names of others that have colors.
const PARTS: &[&str] = &["ansi", "color", "linux", "direct"];
const STARTS: &[&str] = &["rxvt", "screen", "xterm", "vt100", "vt220"];

/// Machines that build and test, whose logs show colors: the first that is there counts.
const BUILDERS: &[(&str, Depth)] = &[
    ("APPVEYOR", 8),
    ("BUILDKITE", 8),
    ("CIRCLECI", 24),
    ("DRONE", 8),
    ("GITEA_ACTIONS", 24),
    ("GITHUB_ACTIONS", 24),
    ("GITLAB_CI", 8),
    ("TRAVIS", 8),
];

/// What [`depth`] asks for.
pub const NAMES: &[&str] = &[
    "FORCE_COLOR",
    "TERM",
    "NODE_DISABLE_COLORS",
    "NO_COLOR",
    "TMUX",
    "TF_BUILD",
    "AGENT_NAME",
    "CI",
    "CI_NAME",
    "APPVEYOR",
    "BUILDKITE",
    "CIRCLECI",
    "DRONE",
    "GITEA_ACTIONS",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "TRAVIS",
    "TEAMCITY_VERSION",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "COLORTERM",
];

/// Whether `term` names a console by its size, as `con80x25`.
fn is_console(term: &str) -> bool {
    let Some((columns, rows)) = term
        .strip_prefix("con")
        .and_then(|size| size.split_once('x'))
    else {
        return false;
    };
    columns.bytes().all(|b| b.is_ascii_digit()) && rows.starts_with(|c: char| c.is_ascii_digit())
}

/// The number `text` starts with, as in a version; 0 without one.
fn major(text: &str) -> u32 {
    let end = text.find(|c: char| !c.is_ascii_digit());
    text[..end.unwrap_or(text.len())].parse().unwrap_or(0)
}

/// What the environment asks for, whatever the terminal.
fn forced(value: &str) -> Depth {
    match value {
        "" | "1" | "true" => 4,
        "2" => 8,
        "3" => 24,
        _ => 1,
    }
}

/// The bits of the colors of a terminal, for what `get` says is in the environment. `modern` is
/// for the consoles of Windows, which need nothing there.
pub fn depth(get: impl Fn(&str) -> Option<String>, modern: bool) -> Depth {
    if let Some(value) = get("FORCE_COLOR") {
        return forced(&value);
    }
    let has = |name: &str| get(name).is_some_and(|value| !value.is_empty());
    let term = get("TERM").unwrap_or_default();
    if has("NODE_DISABLE_COLORS") || has("NO_COLOR") || term == "dumb" {
        return 1;
    }
    if modern {
        return 24;
    }
    if has("TMUX") {
        return 24;
    }
    if get("TF_BUILD").is_some() && get("AGENT_NAME").is_some() {
        return 4;
    }
    if get("CI").is_some() {
        if let Some((_, depth)) = BUILDERS.iter().find(|(name, _)| get(name).is_some()) {
            return *depth;
        }
        return if get("CI_NAME").as_deref() == Some("codeship") {
            8
        } else {
            1
        };
    }
    if let Some(version) = get("TEAMCITY_VERSION") {
        // Since 9.1, whose versions have three parts.
        let mut parts = version.split('.');
        let first = parts.next().map_or(0, major);
        let second = parts.next();
        let is_new = second.is_some() && first > 9
            || first == 9 && parts.next().is_some() && second.map_or(0, major) > 0;
        return if is_new { 4 } else { 1 };
    }
    match get("TERM_PROGRAM").as_deref() {
        Some("iTerm.app") => {
            let version = get("TERM_PROGRAM_VERSION").unwrap_or_default();
            let is_old = ["0.", "1.", "2."]
                .iter()
                .any(|old| version.starts_with(old));
            return if version.is_empty() || is_old { 8 } else { 24 };
        }
        Some("HyperTerm" | "MacTerm") => return 24,
        Some("Apple_Terminal") => return 8,
        _ => {}
    }
    if matches!(get("COLORTERM").as_deref(), Some("truecolor" | "24bit")) {
        return 24;
    }
    if !term.is_empty() {
        if term.contains("truecolor") {
            return 24;
        }
        if term.starts_with("xterm-256") {
            return 8;
        }
        let term = term.to_lowercase();
        if let Some((_, depth)) = TERMS.iter().find(|(name, _)| *name == term) {
            return *depth;
        }
        if PARTS.iter().any(|part| term.contains(part))
            || STARTS.iter().any(|start| term.starts_with(start))
            || is_console(&term)
        {
            return 4;
        }
    }
    if has("COLORTERM") { 4 } else { 1 }
}
