//! Manifest-only plugin declarations: the plugin component and its CLI.
//!
//! These declarations describe how a plugin is presented and deployed —
//! its display name, component roles, execution class, packaging
//! constraints, CLI commands and default keybindings. They feed the
//! generated plugin manifest ([`crate::manifest`]) and never enter
//! interface contract identity ([`crate::canonical`]) or WIT types.
//!
//! The syntax tree and the canonical IR share these span-free types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ast::Access;

/// `component { ... }`: the plugin component a package describes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Independent flags, each one a setting of its own.
pub struct Component {
    /// `name "...";` — display name. Required to generate a manifest.
    pub name: Option<String>,
    /// `description "...";`
    pub description: Option<String>,
    /// `homepage "...";`
    pub homepage: Option<String>,
    /// `roles backend frontend;` — empty means the default (backend).
    pub roles: Vec<ComponentRole>,
    /// `execution native-fast;` — `None` means the default (native-standard).
    pub execution: Option<ExecutionClass>,
    /// `native-abi "MIN" ["MAX"];`
    pub native_abi: Option<ApiRange>,
    /// `plugin-api "MIN" ["MAX"];`
    pub plugin_api: Option<ApiRange>,
    /// `provider-priority N;`
    pub provider_priority: Option<u32>,
    /// `disabled-by-default;` — bundled activation is opt-in.
    pub disabled_by_default: bool,
    /// `live-reload;` — a running host may replace or remove the plugin.
    /// Declared only by a plugin whose deactivation leaves nothing behind;
    /// without it, a change to the plugin waits for a restart.
    pub live_reload: bool,
    /// `exact-host;` — the plugin works only with the exact host build it was
    /// made with, instead of every host with its plugin interface.
    pub exact_host: bool,
    /// `live-settings;` — a running plugin takes changed settings: its backend is told of
    /// them, its frontend is started again with them. Without it, they wait for a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_settings: bool,
    /// `bundled-only "<reason>";` — the implementation needs host
    /// facilities plug-rt does not proxy, so it may only be linked into
    /// the host. It is a packaging constraint, not part of any contract.
    pub bundled_only: Option<String>,
}

/// A role the shared plugin definition exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ComponentRole {
    Backend,
    Frontend,
}

impl ComponentRole {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "backend" => Some(Self::Backend),
            "frontend" => Some(Self::Frontend),
            _ => None,
        }
    }

    /// Manifest spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Frontend => "frontend",
        }
    }
}

/// How the host schedules the plugin's calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionClass {
    NativeFast,
    NativeStandard,
    Interpreter,
}

impl ExecutionClass {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "native-fast" => Some(Self::NativeFast),
            "native-standard" => Some(Self::NativeStandard),
            "interpreter" => Some(Self::Interpreter),
            _ => None,
        }
    }

    /// Manifest spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeFast => "native_fast",
            Self::NativeStandard => "native_standard",
            Self::Interpreter => "interpreter",
        }
    }
}

/// A host API version range, `minimum` and optional `maximum` (`"1.1"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiRange {
    pub minimum: String,
    pub maximum: Option<String>,
}

/// Where a CLI command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CliExecution {
    ProviderExec,
    BackgroundTask,
    CallerProcess,
    RuntimeHook,
}

impl CliExecution {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "provider-exec" => Some(Self::ProviderExec),
            "background-task" => Some(Self::BackgroundTask),
            "caller-process" => Some(Self::CallerProcess),
            "runtime-hook" => Some(Self::RuntimeHook),
            _ => None,
        }
    }

    /// Manifest spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderExec => "provider_exec",
            Self::BackgroundTask => "background_task",
            Self::CallerProcess => "caller_process",
            Self::RuntimeHook => "runtime_hook",
        }
    }
}

/// `cli-command name "summary" { ... }`: a CLI command the plugin handles
/// with an untyped (argv) handler. Typed commands use plugin-level
/// `command` declarations instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Mirrors the manifest's `PluginCommand` flags one to one; each is an
// independent command setting, not a state.
#[allow(clippy::struct_excessive_bools)]
pub struct CliCommand {
    pub name: String,
    pub summary: String,
    /// `path a b;` — empty means `[name]`.
    pub path: Vec<String>,
    /// `alias a b;` — additional CLI paths.
    pub aliases: Vec<Vec<String>>,
    /// `description "...";`
    pub description: Option<String>,
    /// `@access(...)` — what a remote caller needs to run the command.
    pub access: Option<Access>,
    /// `execution caller-process;` — `None` means provider-exec.
    pub execution: Option<CliExecution>,
    /// `accepts-repeat;`
    pub accepts_repeat: bool,
    /// `forward-help;`
    pub forward_help: bool,
    /// `host-instance;` — run on the invoking host's kept instance.
    pub host_instance: bool,
    /// `owns-terminal;` — reads and draws on the terminal itself.
    pub owns_terminal: bool,
    /// `hidden;` — reachable through `bmux plugin run` only.
    pub hidden: bool,
    /// `internal;` — plumbing the plugin dispatches to itself, not a command
    /// for people: kept out of the CLI like `hidden` and out of the command
    /// palette.
    pub internal: bool,
    pub arguments: Vec<CliArgument>,
    pub docs: Vec<String>,
}

impl CliCommand {
    /// The canonical CLI path.
    #[must_use]
    pub fn canonical_path(&self) -> Vec<String> {
        if self.path.is_empty() {
            vec![self.name.clone()]
        } else {
            self.path.clone()
        }
    }

    /// The canonical path followed by every alias.
    pub fn paths(&self) -> impl Iterator<Item = Vec<String>> + '_ {
        std::iter::once(self.canonical_path()).chain(self.aliases.iter().cloned())
    }
}

/// Value kind of a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CliArgumentKind {
    String,
    Integer,
    Boolean,
    Path,
    Choice,
}

impl CliArgumentKind {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "string" => Some(Self::String),
            "integer" => Some(Self::Integer),
            "boolean" => Some(Self::Boolean),
            "path" => Some(Self::Path),
            "choice" => Some(Self::Choice),
            _ => None,
        }
    }

    /// Manifest spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Path => "path",
            Self::Choice => "choice",
        }
    }
}

/// One argument of a [`CliCommand`]:
/// `option NAME: KIND ...;` (a `--NAME` flag), `positional N NAME: KIND ...;`
/// or `arg NAME: KIND ...;` (neither).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Mirrors the manifest's `PluginCommandArgument` flags one to one; each is
// an independent parser setting, not a state.
#[allow(clippy::struct_excessive_bools)]
pub struct CliArgument {
    pub name: String,
    pub kind: CliArgumentKind,
    pub long: Option<String>,
    pub position: Option<u32>,
    pub short: Option<char>,
    pub required: bool,
    pub multiple: bool,
    pub trailing_var_arg: bool,
    pub allow_hyphen_values: bool,
    pub summary: Option<String>,
    pub value_name: Option<String>,
    pub default_value: Option<String>,
    /// `values("a", "b")` — accepted (choice) or suggested values.
    pub values: Vec<String>,
    /// `choice-alias "spelling" "canonical"` — hidden input spellings.
    pub choice_aliases: BTreeMap<String, String>,
    /// `conflicts-with(a, b)` — sibling arguments.
    pub conflicts_with: Vec<String>,
}

/// `cli-help "path words" { summary "..."; order N; before "sibling"; }`:
/// presentation of a contributed CLI leaf or namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliHelp {
    /// Space-separated CLI path.
    pub path: String,
    pub summary: Option<String>,
    pub order: Option<u64>,
    pub before: Option<String>,
}

/// Keymap a default keybinding belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum KeyScope {
    Runtime,
    Global,
    Scroll,
}

impl KeyScope {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "runtime" => Some(Self::Runtime),
            "global" => Some(Self::Global),
            "scroll" => Some(Self::Scroll),
            _ => None,
        }
    }

    /// Manifest spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Global => "global",
            Self::Scroll => "scroll",
        }
    }
}

/// What a default keybinding runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyAction {
    /// `= command-name ["--args"]` — one of this plugin's commands.
    Command {
        name: String,
        arguments: Option<String>,
    },
    /// `= "action"` — any runtime action, verbatim.
    Action(String),
}

/// `keybinding SCOPE "KEY" = ACTION;` — a proposed default binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keybinding {
    pub scope: KeyScope,
    pub key: String,
    pub action: KeyAction,
}

impl Keybinding {
    /// The keymap action string for a plugin with id `plugin`.
    #[must_use]
    pub fn action_string(&self, plugin: &str) -> String {
        match &self.action {
            KeyAction::Command { name, arguments } => match arguments {
                Some(arguments) => format!("plugin:{plugin}:{name} {arguments}"),
                None => format!("plugin:{plugin}:{name}"),
            },
            KeyAction::Action(action) => action.clone(),
        }
    }
}

/// Every manifest-only plugin declaration of one package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSurface {
    pub component: Option<Component>,
    pub cli_commands: Vec<CliCommand>,
    pub cli_help: Vec<CliHelp>,
    /// `cli-shared-namespace WORD;` — namespaces other plugins (or the
    /// host) also contribute to. Commands under them claim their exact
    /// paths instead of the whole namespace.
    pub cli_shared_namespaces: Vec<String>,
    pub keybindings: Vec<Keybinding>,
}

impl PluginSurface {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
