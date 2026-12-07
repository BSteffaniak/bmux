// Format-preserving edit scenarios shared by the fixture generator (tools/toml-reference) and
// `tests/fixtures.rs`. Each scenario applies one of the edits BMUX performs to one document;
// both sides replicate BMUX's edit code with their own document type.

/// The padding the pane runtime writes under `plugins.settings."bmux.pane_runtime".padding`.
pub struct Padding {
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
    pub max_content_width: Option<u16>,
    pub max_content_height: Option<u16>,
    pub horizontal_alignment: &'static str,
    pub vertical_alignment: &'static str,
}

pub enum Edit {
    /// `bmux config set KEY VALUE`: the value text is typed like the CLI types it.
    Set(&'static str, &'static str),
    /// `bmux config profiles set-active NAME`.
    ActiveProfile(&'static str),
    /// The pane runtime's padding command.
    Padding(Padding),
}

pub const PADDING_FULL: Padding = Padding {
    left: 2,
    right: 3,
    top: 1,
    bottom: 0,
    max_content_width: Some(120),
    max_content_height: Some(40),
    horizontal_alignment: "center",
    vertical_alignment: "top",
};

pub const PADDING_UNBOUNDED: Padding = Padding {
    left: 0,
    right: 0,
    top: 0,
    bottom: 0,
    max_content_width: None,
    max_content_height: None,
    horizontal_alignment: "left",
    vertical_alignment: "bottom",
};

pub const EDITS: &[(&str, Edit)] = &[
    ("set_new_section", Edit::Set("plugins.max_loaded", "20")),
    (
        "set_existing_section",
        Edit::Set("general.scrollback_limit", "5000"),
    ),
    ("set_replace_value", Edit::Set("general.shell", "fish")),
    ("set_top_level", Edit::Set("theme", "light")),
    ("set_bool", Edit::Set("behavior.mouse.enabled", "TRUE")),
    ("set_float", Edit::Set("appearance.opacity", "0.75")),
    ("set_float_integral", Edit::Set("appearance.scale", "2.0")),
    ("set_negative", Edit::Set("general.offset", "-12")),
    (
        "set_string_quotes",
        Edit::Set("general.title", "say \"hi\" it's"),
    ),
    (
        "set_string_backslash",
        Edit::Set("general.path", "C:\\tools"),
    ),
    ("set_through_value", Edit::Set("theme.name", "x")),
    ("set_deep_new", Edit::Set("a.b.c.d", "1")),
    (
        "set_dotted_existing",
        Edit::Set("plugins.settings.width", "7"),
    ),
    ("active_profile", Edit::ActiveProfile("work")),
    ("padding_full", Edit::Padding(PADDING_FULL)),
    ("padding_unbounded", Edit::Padding(PADDING_UNBOUNDED)),
];

pub const EDIT_DOCUMENTS: &[(&str, &str)] = &[
    ("empty", ""),
    ("blank", "\n\n"),
    ("comment_only", "# my bmux config\n"),
    (
        "typical",
        "# bmux configuration\n\ntheme = \"dark\" # the theme\n\n[general]\n# which shell\nshell = \"bash\"   # inline note\nscrollback_limit = 1000\n\n[behavior]\n[behavior.mouse]\nenabled = false\n\n[plugins]\nenabled = [\"bmux.tabs\", \"bmux.sidebar\"]  # list\n",
    ),
    (
        "crlf",
        "# crlf file\r\ntheme = \"dark\"\r\n\r\n[general]\r\nshell = \"bash\"\r\n",
    ),
    ("no_trailing_newline", "[general]\nshell = \"zsh\""),
    (
        "dotted_keys",
        "general.shell = \"sh\"\nplugins.settings.width = 3 # dotted\nappearance = { opacity = 1.0 }\n",
    ),
    (
        "inline_plugins",
        "plugins = { settings = { \"bmux.pane_runtime\" = { padding = { left = 1, right = 1, max_content_width = 80 } } } }\n",
    ),
    (
        "padding_table",
        "[plugins.settings.\"bmux.pane_runtime\".padding]\nleft = 4 # keep this comment?\nright = 4\nmax_content_width = 100\nmax_content_height = 30\nhorizontal_alignment = \"right\"\nvertical_alignment = \"center\"\n\n[plugins.settings.\"bmux.pane_runtime\"]\nother = true\n",
    ),
    (
        "plugins_settings_only",
        "[plugins.settings]\nfoo = 1\n\n[general]\nshell = \"x\"\n",
    ),
    (
        "plugins_table",
        "[plugins]\nmax_loaded = 3\n\n[composition]\nprofiles = [\"a\", \"b\"]\n",
    ),
    (
        "composition_profile",
        "[composition]\nactive_profile = \"home\" # current\n\n[composition.profiles.home]\ntheme = \"dark\"\n",
    ),
    (
        "array_of_tables",
        "[[bindings]]\nkey = \"a\"\n\n[[bindings]]\nkey = \"b\"\n\n[general]\nshell = \"sh\"\n",
    ),
    (
        "aligned_and_spaced",
        "[ general ]   # header comment\n  shell   =   \"sh\"\n\tscrollback_limit=10\n\n\n[  plugins . settings  ]\n  width = 1\n",
    ),
    ("theme_value", "theme = \"dark\"\n"),
    (
        "multiline_values",
        "[general]\ntags = [\n  \"a\", # first\n  \"b\",\n]\ndesc = \"\"\"\nline\r\nnext\"\"\"\n",
    ),
    (
        "implicit_parent",
        "[a.b.c]\nx = 1\n\n[general.extra]\ny = 2\n",
    ),
];
