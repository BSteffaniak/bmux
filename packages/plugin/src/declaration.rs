use crate::dependency_version::VersionReq;
use bmux_plugin_sdk::{
    CommandExecutionKind, HostScope, PluginCommand, PluginContext, PluginError,
    PluginEventPublication, PluginEventSubscription, PluginFeature, PluginService, Result,
    VersionRange,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PluginOwnedPath(pub Vec<String>);

impl PluginOwnedPath {
    #[must_use]
    pub fn matches(&self, path: &[String]) -> bool {
        self.0 == path
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.0.is_empty() && self.0.iter().all(|segment| !segment.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PluginId(String);

impl PluginId {
    /// Create a new plugin identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a valid plugin identifier (must
    /// start with a lowercase ASCII letter and contain only lowercase ASCII
    /// letters, digits, hyphens, underscores, and dots), or the name the host
    /// itself calls with.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if is_valid_plugin_id(&value) && value != bmux_plugin_sdk::HOST_CALLER {
            Ok(Self(value))
        } else {
            Err(PluginError::InvalidPluginId { id: value })
        }
    }

    #[must_use]
    pub const fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginEntrypoint {
    /// Loaded through the shared scoped definition ABI.
    Native,
    Process {
        command: String,
        args: Vec<String>,
        persistent_worker: bool,
        /// The version of the process protocol it speaks.
        protocol: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PluginExecutionClass {
    NativeFast,
    #[default]
    NativeStandard,
    Interpreter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Independent flags, each one a setting of its own.
pub struct PluginLifecycle {
    #[serde(default = "default_true")]
    pub activate_on_startup: bool,
    #[serde(default)]
    pub receive_events: bool,
    /// Whether a running host may replace or remove the plugin. Only a plugin
    /// that declares it is changed without a restart.
    #[serde(default)]
    pub allow_hot_reload: bool,
    /// Whether the running plugin takes changed settings: its backend is told
    /// of them, its frontend is started again with them.
    #[serde(default)]
    pub live_settings: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDependency {
    pub plugin_id: PluginId,
    #[serde(default = "default_dependency_version_req")]
    pub version_req: String,
    #[serde(default = "default_true")]
    pub required: bool,
}

impl PluginDependency {
    /// # Errors
    ///
    /// Returns an error when the version requirement cannot be parsed.
    pub fn parsed_version_req(&self) -> Result<VersionReq> {
        VersionReq::parse(&self.version_req).map_err(|error| {
            PluginError::InvalidDependencyVersion {
                plugin_id: self.plugin_id.as_str().to_string(),
                dependency_id: self.plugin_id.as_str().to_string(),
                version_req: self.version_req.clone(),
                details: error.to_string(),
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDeclaration {
    pub id: PluginId,
    pub display_name: String,
    pub plugin_version: String,
    pub plugin_api: VersionRange,
    pub native_abi: VersionRange,
    pub entrypoint: PluginEntrypoint,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub provider_priority: i32,
    #[serde(default)]
    pub execution_class: PluginExecutionClass,
    #[serde(default)]
    pub concurrency: bmux_plugin_runtime::PluginConcurrencyConfig,
    #[serde(default)]
    pub owns_namespaces: BTreeSet<String>,
    #[serde(default)]
    pub owns_paths: BTreeSet<PluginOwnedPath>,
    #[serde(default)]
    pub optional_capabilities: BTreeSet<HostScope>,
    #[serde(default, alias = "required_host_scopes")]
    pub required_capabilities: BTreeSet<HostScope>,
    #[serde(default)]
    pub provided_capabilities: BTreeSet<HostScope>,
    #[serde(default)]
    pub provided_features: BTreeSet<PluginFeature>,
    #[serde(default)]
    pub services: Vec<PluginService>,
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
    #[serde(default)]
    pub event_subscriptions: Vec<PluginEventSubscription>,
    #[serde(default)]
    pub event_publications: Vec<PluginEventPublication>,
    #[serde(default)]
    pub dependencies: Vec<PluginDependency>,
    #[serde(default)]
    pub lifecycle: PluginLifecycle,
    #[serde(default)]
    pub ready_signals: Vec<bmux_plugin_sdk::ReadySignalDecl>,
}

impl PluginDeclaration {
    fn validate_version_ranges(&self) -> Result<()> {
        for (field, range) in [
            ("plugin_api", self.plugin_api),
            ("native_abi", self.native_abi),
        ] {
            if range.maximum.is_some_and(|maximum| maximum < range.minimum) {
                return Err(PluginError::InvalidVersionRange {
                    plugin_id: self.id.as_str().to_string(),
                    field,
                    details: "maximum must be at least minimum".into(),
                });
            }
        }
        Ok(())
    }

    fn validate_runtime_hook_capability(&self, command: &PluginCommand) -> Result<()> {
        if matches!(command.execution, CommandExecutionKind::RuntimeHook)
            && !self
                .required_capabilities
                .iter()
                .any(HostScope::is_hot_path)
        {
            return Err(PluginError::MissingRequiredCapability {
                plugin_id: self.id.as_str().to_string(),
                capability: "bmux.terminal.input_intercept".to_string(),
            });
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error for inverted version bounds, duplicate command names or
    /// runtime hook commands without a hot-path capability.
    pub fn validate(&self) -> Result<()> {
        self.validate_version_ranges()?;
        let mut command_names = BTreeSet::new();
        let mut dependency_ids = BTreeSet::new();
        for command in &self.commands {
            if !command_names.insert(command.name.clone()) {
                return Err(PluginError::DuplicateCommand {
                    plugin_id: self.id.as_str().to_string(),
                    command: command.name.clone(),
                });
            }

            self.validate_runtime_hook_capability(command)?;

            let canonical_path = command.canonical_path();
            if canonical_path.is_empty() || canonical_path.iter().any(std::string::String::is_empty)
            {
                return Err(PluginError::InvalidPluginCommandPath {
                    plugin_id: self.id.as_str().to_string(),
                    command: command.name.clone(),
                });
            }

            let mut seen_paths = BTreeSet::from([canonical_path]);
            for alias in &command.aliases {
                if alias.is_empty() || alias.iter().any(std::string::String::is_empty) {
                    return Err(PluginError::InvalidPluginCommandPath {
                        plugin_id: self.id.as_str().to_string(),
                        command: command.name.clone(),
                    });
                }
                if !seen_paths.insert(alias.clone()) {
                    return Err(PluginError::DuplicatePluginCommandAlias {
                        plugin_id: self.id.as_str().to_string(),
                        command: command.name.clone(),
                    });
                }
            }
        }

        for namespace in &self.owns_namespaces {
            if namespace.trim().is_empty() || namespace.split_whitespace().count() != 1 {
                return Err(PluginError::InvalidPluginCommandPath {
                    plugin_id: self.id.as_str().to_string(),
                    command: format!("namespace:{namespace}"),
                });
            }
        }
        for path in &self.owns_paths {
            if !path.is_valid() {
                return Err(PluginError::InvalidPluginCommandPath {
                    plugin_id: self.id.as_str().to_string(),
                    command: format!("owned_path:{}", path.0.join(" ")),
                });
            }
        }

        for capability in &self.provided_capabilities {
            if self.required_capabilities.contains(capability) {
                return Err(PluginError::CapabilitySelfRequirement {
                    plugin_id: self.id.as_str().to_string(),
                    capability: capability.as_str().to_string(),
                });
            }
        }

        for service in &self.services {
            service.validate(self.id.as_str())?;
            if !self.provided_capabilities.contains(&service.capability) {
                return Err(PluginError::UnownedServiceCapability {
                    plugin_id: self.id.as_str().to_string(),
                    capability: service.capability.as_str().to_string(),
                    interface_id: service.interface_id.clone(),
                });
            }
        }

        for dependency in &self.dependencies {
            if dependency.plugin_id == self.id {
                return Err(PluginError::PluginDependencyOnSelf {
                    plugin_id: self.id.as_str().to_string(),
                });
            }
            if !dependency_ids.insert(dependency.plugin_id.as_str().to_string()) {
                return Err(PluginError::DuplicatePluginDependency {
                    plugin_id: self.id.as_str().to_string(),
                    dependency_id: dependency.plugin_id.as_str().to_string(),
                });
            }
            VersionReq::parse(&dependency.version_req).map_err(|error| {
                PluginError::InvalidDependencyVersion {
                    plugin_id: self.id.as_str().to_string(),
                    dependency_id: dependency.plugin_id.as_str().to_string(),
                    version_req: dependency.version_req.clone(),
                    details: error.to_string(),
                }
            })?;
        }

        Ok(())
    }
}

impl Default for PluginLifecycle {
    fn default() -> Self {
        Self {
            activate_on_startup: true,
            receive_events: false,
            allow_hot_reload: false,
            live_settings: false,
        }
    }
}

pub trait NativePlugin: Send + Sync {
    fn declaration(&self) -> &PluginDeclaration;

    /// # Errors
    ///
    /// Returns an error if the context setup fails.
    fn activate(&mut self, _context: &mut PluginContext<'_>) -> Result<()> {
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if the cleanup fails.
    fn deactivate(&mut self, _context: &mut PluginContext<'_>) -> Result<()> {
        Ok(())
    }
}

const fn default_true() -> bool {
    true
}

fn is_valid_plugin_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    if !first.is_ascii_lowercase() {
        return false;
    }

    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_' | '.'))
}

fn default_dependency_version_req() -> String {
    "*".to_string()
}

#[cfg(test)]
mod tests {
    use super::{PluginDeclaration, PluginDependency, PluginEntrypoint, PluginId};
    use bmux_plugin_sdk::{
        ApiVersion, CommandExecutionKind, HostScope, PluginCommand, VersionRange,
    };
    use std::collections::BTreeSet;

    #[test]
    fn plugin_id_requires_stable_ascii_format() {
        assert!(PluginId::new("git.status").is_ok());
        assert!(PluginId::new("GitStatus").is_err());
        // What a provider reads for a person, or for a plugin of another machine.
        assert!(PluginId::new(bmux_plugin_sdk::HOST_CALLER).is_err());
        assert!(PluginId::new(bmux_plugin_sdk::remote_caller("git.status")).is_err());
    }

    #[test]
    fn validate_rejects_duplicate_commands() {
        let declaration = PluginDeclaration {
            id: PluginId::new("example.plugin").expect("id should parse"),
            display_name: "Example".to_string(),
            plugin_version: "0.1.0".to_string(),
            plugin_api: VersionRange::at_least(ApiVersion::new(1, 0)),
            native_abi: VersionRange::at_least(ApiVersion::new(1, 0)),
            entrypoint: PluginEntrypoint::Native,
            description: None,
            homepage: None,
            provider_priority: 0,
            execution_class: super::PluginExecutionClass::NativeStandard,
            concurrency: bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            owns_namespaces: BTreeSet::new(),
            owns_paths: BTreeSet::new(),
            optional_capabilities: BTreeSet::new(),
            required_capabilities: BTreeSet::new(),
            provided_capabilities: BTreeSet::new(),
            provided_features: BTreeSet::new(),
            services: Vec::new(),
            commands: vec![
                PluginCommand {
                    name: "run".to_string(),
                    path: Vec::new(),
                    aliases: Vec::new(),
                    summary: "run".to_string(),
                    description: None,
                    arguments: Vec::new(),
                    execution: CommandExecutionKind::ProviderExec,
                    expose_in_cli: true,
                    internal: false,
                    accepts_repeat: false,
                    forward_help: false,
                    host_instance: false,
                    owns_terminal: false,
                    access: None,
                },
                PluginCommand {
                    name: "run".to_string(),
                    path: Vec::new(),
                    aliases: Vec::new(),
                    summary: "again".to_string(),
                    description: None,
                    arguments: Vec::new(),
                    execution: CommandExecutionKind::ProviderExec,
                    expose_in_cli: true,
                    internal: false,
                    accepts_repeat: false,
                    forward_help: false,
                    host_instance: false,
                    owns_terminal: false,
                    access: None,
                },
            ],
            event_subscriptions: Vec::new(),
            event_publications: Vec::new(),
            dependencies: Vec::new(),
            lifecycle: super::PluginLifecycle::default(),
            ready_signals: Vec::new(),
        };

        assert!(declaration.validate().is_err());
    }

    #[test]
    fn validate_allows_runtime_hook_when_hot_path_scope_exists() {
        let mut required_capabilities = BTreeSet::new();
        required_capabilities
            .insert(HostScope::new("bmux.terminal.input_intercept").expect("scope should parse"));

        let declaration = PluginDeclaration {
            id: PluginId::new("example.runtime").expect("id should parse"),
            display_name: "Runtime".to_string(),
            plugin_version: "0.1.0".to_string(),
            plugin_api: VersionRange::at_least(ApiVersion::new(1, 0)),
            native_abi: VersionRange::at_least(ApiVersion::new(1, 0)),
            entrypoint: PluginEntrypoint::Native,
            description: None,
            homepage: None,
            provider_priority: 0,
            execution_class: super::PluginExecutionClass::NativeStandard,
            concurrency: bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            owns_namespaces: BTreeSet::new(),
            owns_paths: BTreeSet::new(),
            optional_capabilities: BTreeSet::new(),
            required_capabilities,
            provided_capabilities: BTreeSet::new(),
            provided_features: BTreeSet::new(),
            services: Vec::new(),
            commands: vec![PluginCommand {
                name: "runtime".to_string(),
                path: Vec::new(),
                aliases: Vec::new(),
                summary: "runtime".to_string(),
                description: None,
                arguments: Vec::new(),
                execution: CommandExecutionKind::RuntimeHook,
                expose_in_cli: true,
                internal: false,
                accepts_repeat: false,
                forward_help: false,
                host_instance: false,
                owns_terminal: false,
                access: None,
            }],
            event_subscriptions: Vec::new(),
            event_publications: Vec::new(),
            dependencies: Vec::new(),
            lifecycle: super::PluginLifecycle::default(),
            ready_signals: Vec::new(),
        };

        assert!(declaration.validate().is_ok());
    }

    #[test]
    fn validate_rejects_duplicate_dependencies() {
        let declaration = PluginDeclaration {
            id: PluginId::new("example.plugin").expect("id should parse"),
            display_name: "Example".to_string(),
            plugin_version: "0.1.0".to_string(),
            plugin_api: VersionRange::at_least(ApiVersion::new(1, 0)),
            native_abi: VersionRange::at_least(ApiVersion::new(1, 0)),
            entrypoint: PluginEntrypoint::Native,
            description: None,
            homepage: None,
            provider_priority: 0,
            execution_class: super::PluginExecutionClass::NativeStandard,
            concurrency: bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            owns_namespaces: BTreeSet::new(),
            owns_paths: BTreeSet::new(),
            optional_capabilities: BTreeSet::new(),
            required_capabilities: BTreeSet::new(),
            provided_capabilities: BTreeSet::new(),
            provided_features: BTreeSet::new(),
            services: Vec::new(),
            commands: Vec::new(),
            event_subscriptions: Vec::new(),
            event_publications: Vec::new(),
            dependencies: vec![
                PluginDependency {
                    plugin_id: PluginId::new("bmux.sessions").expect("dep id should parse"),
                    version_req: "^0.1".to_string(),
                    required: true,
                },
                PluginDependency {
                    plugin_id: PluginId::new("bmux.sessions").expect("dep id should parse"),
                    version_req: "^0.1".to_string(),
                    required: true,
                },
            ],
            lifecycle: super::PluginLifecycle::default(),
            ready_signals: Vec::new(),
        };

        assert!(declaration.validate().is_err());
    }
}
