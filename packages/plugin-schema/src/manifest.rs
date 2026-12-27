//! Generate a plugin manifest from a BPDL package.
//!
//! BPDL is the single source of truth for a plugin manifest. Every key is
//! generated from the package (its single `world`, its manifest-only
//! [`crate::component`] declarations and its `contribute` statements) or
//! from the implementing crate's Cargo metadata ([`Release`]):
//!
//! | Generated key            | Source                                               |
//! |--------------------------|------------------------------------------------------|
//! | `id`                     | the package id (`plugin <id> version N;`)            |
//! | `version`                | the implementing crate's Cargo version               |
//! | `name`, `description`, `homepage`, `provider_priority`, `enabled_by_default`, `live_reload`, `live_settings`, `exact_host`, `execution_class`, `component_roles`, `bundled_only`, `native_abi`, `plugin_api` | `component { ... }` |
//! | `services`               | `provide <iface>` (capability, kind, `@reentrant` ops, `@access` classes) and `provide opaque` |
//! | `contracts`              | every provided service: wire id, major = `@interface-version` or 1 |
//! | `provided_capabilities`  | provided services' capabilities and `provide capability` |
//! | `required_capabilities`  | `require <iface>` capabilities and `require capability` |
//! | `optional_capabilities`  | the `require optional ...` forms                     |
//! | `provided_features`      | `provide feature <id>`                               |
//! | `ready_signals`          | `provide signal <name> "description"`                |
//! | `dependencies`           | `require [optional] plugin <id> "<version-req>"`     |
//! | `event_publications`     | `publish "<kind>" [state \| stream] [forward]`       |
//! | `event_subscriptions`    | `subscribe "<kind>", ...`                            |
//! | `commands`               | plugin-level `command` and `cli-command` declarations |
//! | `owns_namespaces`, `owns_paths` | derived from command paths and `cli-shared-namespace` |
//! | `cli_help`               | `cli-help "<path>" { ... }`                          |
//! | `keybindings`            | `keybinding <keymap> "<key>" = ...`                  |
//! | `extensions`             | `contribute <point>@N { ... }` (typed-stable payload) |
//!
//! Installation-local keys (`entry`, `runtime`, `artifact_sha256`) are
//! written by packaging into the installed sidecar, never here: only a
//! process plugin, which is not packaged, gets its entry with its manifest
//! ([`generate_process`]). The result is plain TOML the host reads without
//! running plugin code.

use std::collections::{BTreeMap, BTreeSet};

use crate::Error;
use crate::component::{CliArgument, CliCommand, CliExecution, ComponentRole, ExecutionClass};
use crate::ir::{Literal, Package, PackageSet, ServiceKind, Type, WorldItem};

fn manifest_error(message: impl Into<String>) -> Error {
    Error::Validate {
        message: message.into(),
    }
}

/// One generated `[[services]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEntry {
    pub capability: String,
    pub interface_id: String,
    pub kind: ServiceKind,
    pub reentrant_operations: BTreeSet<String>,
    /// Interface-wide `@access` class.
    pub access: Option<crate::ast::Access>,
    /// Per-operation `@access` overrides.
    pub operation_access: BTreeMap<String, crate::ast::Access>,
}

/// One generated `[[contracts]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractEntry {
    pub interface_id: String,
    pub major: u32,
    pub minor: u32,
}

/// Everything a package's world contributes to its manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorldDeclarations {
    pub services: Vec<ServiceEntry>,
    pub contracts: Vec<ContractEntry>,
    pub provided_capabilities: Vec<String>,
    pub required_capabilities: Vec<String>,
    pub optional_capabilities: Vec<String>,
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

impl WorldDeclarations {
    fn provide(&mut self, service: ServiceEntry, major: u32) -> Result<(), Error> {
        if self.services.iter().any(|existing| {
            existing.capability == service.capability
                && existing.kind == service.kind
                && existing.interface_id == service.interface_id
        }) {
            return Err(manifest_error(format!(
                "world provides `{}` ({}) more than once",
                service.interface_id,
                service.kind.as_str()
            )));
        }
        match self
            .contracts
            .iter()
            .find(|contract| contract.interface_id == service.interface_id)
        {
            Some(existing) if existing.major != major => {
                return Err(manifest_error(format!(
                    "world provides `{}` with conflicting majors {} and {major}",
                    service.interface_id, existing.major
                )));
            }
            Some(_) => {}
            None => self.contracts.push(ContractEntry {
                interface_id: service.interface_id.clone(),
                major,
                minor: 0,
            }),
        }
        push_unique(&mut self.provided_capabilities, &service.capability);
        self.services.push(service);
        Ok(())
    }

    fn require(&mut self, capability: &str, optional: bool) {
        if optional {
            push_unique(&mut self.optional_capabilities, capability);
        } else {
            push_unique(&mut self.required_capabilities, capability);
        }
    }
}

/// The package's only world.
fn single_world(package: &Package) -> Result<&crate::ir::World, Error> {
    match package.worlds.as_slice() {
        [world] => Ok(world),
        [] => Err(manifest_error(format!(
            "package `{}` declares no `world`; manifests are generated from exactly one",
            package.id
        ))),
        _ => Err(manifest_error(format!(
            "package `{}` declares several worlds; manifests are generated from exactly one",
            package.id
        ))),
    }
}

/// Resolve a world's interface reference to the interface and the id of
/// the capability it declares, if any.
fn resolve_interface<'a>(
    set: &'a PackageSet,
    package: &'a Package,
    world: &str,
    reference: &crate::ir::InterfaceRef,
) -> Result<(&'a crate::ir::Interface, Option<&'a str>), Error> {
    let owner = match &reference.import {
        None => package,
        Some(alias) => set.imported(package, alias).ok_or_else(|| {
            manifest_error(format!(
                "world `{world}` names import `{alias}`, whose schema was not supplied"
            ))
        })?,
    };
    let iface = owner
        .find_interface(&reference.name, reference.version)
        .ok_or_else(|| {
            manifest_error(format!(
                "world `{world}` names unknown interface `{}`",
                reference.name
            ))
        })?;
    let capability = match &iface.capability {
        Some(name) => Some(owner.capability_id(name).ok_or_else(|| {
            manifest_error(format!(
                "interface `{}` names undeclared capability `{name}`",
                iface.name
            ))
        })?),
        None => None,
    };
    Ok((iface, capability))
}

/// Resolve the single world of `package` into manifest declarations.
///
/// # Errors
///
/// Returns an error when the package has no world or several, or when a
/// world entry names an interface that cannot be resolved through `set`.
pub fn world_declarations(set: &PackageSet, package: &Package) -> Result<WorldDeclarations, Error> {
    let world = single_world(package)?;
    let resolve = |reference| resolve_interface(set, package, &world.name, reference);
    let mut declarations = WorldDeclarations::default();
    for item in &world.items {
        match item {
            WorldItem::Provide {
                interface,
                capability,
                ..
            } => {
                let (iface, declared) = resolve(interface)?;
                let kind = iface.service_kind().ok_or_else(|| {
                    manifest_error(format!(
                        "world `{}` provides `{}`, which has no operations or events",
                        world.name, iface.name
                    ))
                })?;
                let capability = declared
                    .or(capability.as_deref())
                    .ok_or_else(|| {
                        manifest_error(format!(
                            "world `{}` must name the capability guarding `{}`",
                            world.name, iface.name
                        ))
                    })?
                    .to_string();
                declarations.provide(
                    ServiceEntry {
                        capability,
                        interface_id: iface.wire_id(),
                        kind,
                        reentrant_operations: iface
                            .reentrant_operations()
                            .map(str::to_string)
                            .collect(),
                        access: iface.access,
                        operation_access: iface
                            .items
                            .iter()
                            .filter_map(|item| match item {
                                crate::ir::Item::Function(function) => function
                                    .access
                                    .map(|access| (function.name.clone(), access)),
                                _ => None,
                            })
                            .collect(),
                    },
                    iface.major(),
                )?;
            }
            WorldItem::ProvideOpaque {
                name,
                version,
                kind,
                capability,
                ..
            } => declarations.provide(
                ServiceEntry {
                    capability: capability.clone(),
                    interface_id: version
                        .map_or_else(|| name.clone(), |version| format!("{name}/v{version}")),
                    kind: *kind,
                    reentrant_operations: BTreeSet::new(),
                    access: None,
                    operation_access: BTreeMap::new(),
                },
                version.unwrap_or(1),
            )?,
            WorldItem::ProvideCapability { capability, .. } => {
                push_unique(&mut declarations.provided_capabilities, capability);
            }
            WorldItem::Require {
                interface,
                optional,
                ..
            } => {
                if let (_, Some(capability)) = resolve(interface)? {
                    declarations.require(capability, *optional);
                }
            }
            WorldItem::RequireCapability {
                capability,
                optional,
                ..
            } => declarations.require(capability, *optional),
            WorldItem::ProvideFeature { .. }
            | WorldItem::ProvideSignal { .. }
            | WorldItem::Publish { .. }
            | WorldItem::Subscribe { .. }
            | WorldItem::RequirePlugin { .. } => {}
        }
    }
    Ok(declarations)
}

fn strings(values: &[String]) -> bmux_toml::Value {
    bmux_toml::Value::Array(
        values
            .iter()
            .cloned()
            .map(bmux_toml::Value::String)
            .collect(),
    )
}

fn command_argument(param: &crate::ir::Field) -> bmux_toml::Table {
    let mut argument = bmux_toml::Table::new();
    let (inner, optional, multiple) = match &param.ty {
        Type::Option(inner) => (inner.as_ref(), true, false),
        Type::List(inner) => (inner.as_ref(), true, true),
        other => (other, false, false),
    };
    let kind = match inner {
        Type::Primitive(crate::ir::Primitive::Bool) => "boolean",
        Type::Primitive(
            crate::ir::Primitive::U8
            | crate::ir::Primitive::U16
            | crate::ir::Primitive::U32
            | crate::ir::Primitive::U64
            | crate::ir::Primitive::I8
            | crate::ir::Primitive::I16
            | crate::ir::Primitive::I32
            | crate::ir::Primitive::I64,
        ) => "integer",
        _ => "string",
    };
    argument.insert("name".into(), param.name.clone().into());
    argument.insert("long".into(), param.name.clone().into());
    argument.insert("kind".into(), kind.into());
    if !optional && kind != "boolean" {
        argument.insert("required".into(), true.into());
    }
    if multiple {
        argument.insert("multiple".into(), true.into());
    }
    if let Some(summary) = param.docs.first() {
        argument.insert("summary".into(), summary.clone().into());
    }
    argument
}

fn typed_commands(package: &Package) -> impl Iterator<Item = bmux_toml::Value> + '_ {
    package.commands.iter().map(|command| {
        let mut entry = bmux_toml::Table::new();
        entry.insert("name".into(), command.name.clone().into());
        entry.insert(
            "path".into(),
            bmux_toml::Value::Array(vec![command.name.clone().into()]),
        );
        let summary = command
            .title
            .clone()
            .or_else(|| command.docs.first().cloned())
            .unwrap_or_else(|| command.name.clone());
        entry.insert("summary".into(), summary.into());
        entry.insert("expose_in_cli".into(), true.into());
        entry.insert(
            "arguments".into(),
            bmux_toml::Value::Array(
                command
                    .params
                    .iter()
                    .map(|param| bmux_toml::Value::Table(command_argument(param)))
                    .collect(),
            ),
        );
        bmux_toml::Value::Table(entry)
    })
}

/// One generated `[[services]]` table.
fn service_table(service: &ServiceEntry) -> bmux_toml::Value {
    let mut entry = BTreeMap::new();
    entry.insert("capability", service.capability.clone().into());
    entry.insert("interface_id", service.interface_id.clone().into());
    entry.insert("kind", service.kind.as_str().into());
    if !service.reentrant_operations.is_empty() {
        entry.insert(
            "reentrant_operations",
            bmux_toml::Value::Array(
                service
                    .reentrant_operations
                    .iter()
                    .cloned()
                    .map(bmux_toml::Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(access) = service.access {
        entry.insert("access", access.as_str().into());
    }
    if !service.operation_access.is_empty() {
        entry.insert(
            "operation_access",
            bmux_toml::Value::Table(
                service
                    .operation_access
                    .iter()
                    .map(|(operation, access)| (operation.clone(), access.as_str().into()))
                    .collect(),
            ),
        );
    }
    bmux_toml::Value::Table(
        entry
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

/// Facts the manifest takes from the implementing crate's Cargo metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The implementation's package version (`CARGO_PKG_VERSION`).
    pub version: String,
}

fn string_list<'a>(values: impl IntoIterator<Item = &'a String>) -> bmux_toml::Value {
    bmux_toml::Value::Array(
        values
            .into_iter()
            .cloned()
            .map(bmux_toml::Value::String)
            .collect(),
    )
}

/// Insert `value` under `key` when it is present.
fn put(table: &mut bmux_toml::Table, key: &str, value: Option<impl Into<bmux_toml::Value>>) {
    if let Some(value) = value {
        table.insert(key.to_string(), value.into());
    }
}

/// Insert `true` under `key` when `flag` is set.
fn flag(table: &mut bmux_toml::Table, key: &str, flag: bool) {
    if flag {
        table.insert(key.to_string(), true.into());
    }
}

fn cli_argument(argument: &CliArgument) -> bmux_toml::Value {
    let mut entry = bmux_toml::Table::new();
    entry.insert("name".into(), argument.name.clone().into());
    entry.insert("kind".into(), argument.kind.as_str().into());
    if !argument.values.is_empty() {
        entry.insert("choice_values".into(), string_list(&argument.values));
    }
    if !argument.choice_aliases.is_empty() {
        entry.insert(
            "choice_aliases".into(),
            bmux_toml::Value::Table(
                argument
                    .choice_aliases
                    .iter()
                    .map(|(spelling, canonical)| (spelling.clone(), canonical.clone().into()))
                    .collect(),
            ),
        );
    }
    put(&mut entry, "default_value", argument.default_value.clone());
    if !argument.conflicts_with.is_empty() {
        entry.insert(
            "conflicts_with".into(),
            string_list(&argument.conflicts_with),
        );
    }
    put(&mut entry, "position", argument.position.map(i64::from));
    put(&mut entry, "long", argument.long.clone());
    put(
        &mut entry,
        "short",
        argument.short.map(|short| short.to_string()),
    );
    flag(&mut entry, "required", argument.required);
    flag(&mut entry, "multiple", argument.multiple);
    flag(&mut entry, "trailing_var_arg", argument.trailing_var_arg);
    flag(
        &mut entry,
        "allow_hyphen_values",
        argument.allow_hyphen_values,
    );
    put(&mut entry, "summary", argument.summary.clone());
    put(&mut entry, "value_name", argument.value_name.clone());
    bmux_toml::Value::Table(entry)
}

fn cli_command(command: &CliCommand) -> bmux_toml::Value {
    let mut entry = bmux_toml::Table::new();
    entry.insert("name".into(), command.name.clone().into());
    entry.insert("path".into(), string_list(&command.canonical_path()));
    if !command.aliases.is_empty() {
        entry.insert(
            "aliases".into(),
            bmux_toml::Value::Array(command.aliases.iter().map(string_list).collect()),
        );
    }
    entry.insert("summary".into(), command.summary.clone().into());
    put(&mut entry, "description", command.description.clone());
    if !command.arguments.is_empty() {
        entry.insert(
            "arguments".into(),
            bmux_toml::Value::Array(command.arguments.iter().map(cli_argument).collect()),
        );
    }
    put(
        &mut entry,
        "execution",
        command.execution.map(CliExecution::as_str),
    );
    entry.insert(
        "expose_in_cli".into(),
        (!command.hidden && !command.internal).into(),
    );
    flag(&mut entry, "internal", command.internal);
    flag(&mut entry, "accepts_repeat", command.accepts_repeat);
    flag(&mut entry, "forward_help", command.forward_help);
    flag(&mut entry, "host_instance", command.host_instance);
    flag(&mut entry, "owns_terminal", command.owns_terminal);
    put(
        &mut entry,
        "access",
        command.access.map(crate::ast::Access::as_str),
    );
    bmux_toml::Value::Table(entry)
}

/// CLI ownership: typed commands own their path; a `cli-command` owns the
/// first word of each of its paths as a namespace, except under a
/// `cli-shared-namespace`, where it owns exactly its paths. A hidden command
/// without an explicit `path` claims nothing.
fn claim_cli(table: &mut bmux_toml::Table, package: &Package) {
    let surface = &package.surface;
    let mut namespaces = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for command in &package.commands {
        paths.insert(vec![command.name.clone()]);
    }
    // A hidden or internal command without a `path` is reached only through
    // `bmux plugin run`: it has no CLI path to claim.
    for command in surface
        .cli_commands
        .iter()
        .filter(|command| !((command.hidden || command.internal) && command.path.is_empty()))
    {
        for path in command.paths() {
            if surface.cli_shared_namespaces.contains(&path[0]) {
                paths.insert(path);
            } else {
                namespaces.insert(path[0].clone());
            }
        }
    }
    if !namespaces.is_empty() {
        table.insert("owns_namespaces".into(), string_list(&namespaces));
    }
    if !paths.is_empty() {
        table.insert(
            "owns_paths".into(),
            bmux_toml::Value::Array(paths.iter().map(string_list).collect()),
        );
    }
    if !surface.cli_help.is_empty() {
        let help = surface
            .cli_help
            .iter()
            .map(|help| {
                let mut entry = bmux_toml::Table::new();
                put(&mut entry, "summary", help.summary.clone());
                put(
                    &mut entry,
                    "order",
                    help.order
                        .map(|order| i64::try_from(order).unwrap_or(i64::MAX)),
                );
                put(&mut entry, "before", help.before.clone());
                (help.path.clone(), bmux_toml::Value::Table(entry))
            })
            .collect();
        table.insert("cli_help".into(), bmux_toml::Value::Table(help));
    }
}

fn component_settings(
    table: &mut bmux_toml::Table,
    package: &Package,
    release: &Release,
) -> Result<(), Error> {
    let component = package.surface.component.as_ref().ok_or_else(|| {
        manifest_error(format!(
            "package `{}` declares no `component {{ name \"...\"; }}`; a plugin manifest needs one",
            package.id
        ))
    })?;
    let name = component.name.clone().ok_or_else(|| {
        manifest_error(format!(
            "the component of `{}` must declare its display `name`",
            package.id
        ))
    })?;
    table.insert("id".into(), package.id.clone().into());
    table.insert("name".into(), name.into());
    table.insert("version".into(), release.version.clone().into());
    put(table, "description", component.description.clone());
    put(table, "homepage", component.homepage.clone());
    put(
        table,
        "provider_priority",
        component.provider_priority.map(i64::from),
    );
    if component.disabled_by_default {
        table.insert("enabled_by_default".into(), false.into());
    }
    if component.live_reload {
        table.insert("live_reload".into(), true.into());
    }
    if component.exact_host {
        table.insert("exact_host".into(), true.into());
    }
    if component.live_settings {
        table.insert("live_settings".into(), true.into());
    }
    put(
        table,
        "execution_class",
        component.execution.map(ExecutionClass::as_str),
    );
    let roles = if component.roles.is_empty() {
        vec![ComponentRole::Backend]
    } else {
        component.roles.clone()
    };
    table.insert(
        "component_roles".into(),
        bmux_toml::Value::Array(roles.iter().map(|role| role.as_str().into()).collect()),
    );
    put(table, "bundled_only", component.bundled_only.clone());
    for (key, range) in [
        ("native_abi", &component.native_abi),
        ("plugin_api", &component.plugin_api),
    ] {
        if let Some(range) = range {
            let mut entry = bmux_toml::Table::new();
            entry.insert("minimum".into(), range.minimum.clone().into());
            put(&mut entry, "maximum", range.maximum.clone());
            table.insert(key.into(), bmux_toml::Value::Table(entry));
        }
    }
    Ok(())
}

/// Features, dependencies, publications, subscriptions and ready signals
/// declared by the world.
fn world_settings(table: &mut bmux_toml::Table, package: &Package) -> Result<(), Error> {
    let world = single_world(package)?;
    let mut features = BTreeSet::new();
    let mut dependencies = Vec::new();
    let mut publications = Vec::new();
    let mut subscriptions = Vec::new();
    let mut signals = Vec::new();
    for item in &world.items {
        match item {
            WorldItem::ProvideFeature { feature, .. } => {
                features.insert(feature.clone());
            }
            WorldItem::RequirePlugin {
                plugin,
                version_req,
                optional,
                ..
            } => {
                let mut entry = bmux_toml::Table::new();
                entry.insert("plugin_id".into(), plugin.clone().into());
                put(&mut entry, "version_req", version_req.clone());
                if *optional {
                    entry.insert("required".into(), false.into());
                }
                dependencies.push(bmux_toml::Value::Table(entry));
            }
            WorldItem::Publish {
                kind,
                state,
                stream,
                forward,
                ..
            } => {
                let mut entry = bmux_toml::Table::new();
                entry.insert("kind".into(), kind.clone().into());
                entry.insert(
                    "delivery".into(),
                    if *state {
                        "state"
                    } else if *stream {
                        "stream"
                    } else {
                        "broadcast"
                    }
                    .into(),
                );
                entry.insert("forward_to_streaming_clients".into(), (*forward).into());
                publications.push(bmux_toml::Value::Table(entry));
            }
            WorldItem::Subscribe { kinds, .. } => {
                let mut entry = bmux_toml::Table::new();
                entry.insert("kinds".into(), string_list(kinds));
                subscriptions.push(bmux_toml::Value::Table(entry));
            }
            WorldItem::ProvideSignal {
                name, description, ..
            } => {
                let mut entry = bmux_toml::Table::new();
                entry.insert("name".into(), name.clone().into());
                put(&mut entry, "description", description.clone());
                signals.push(bmux_toml::Value::Table(entry));
            }
            _ => {}
        }
    }
    if !features.is_empty() {
        table.insert("provided_features".into(), string_list(&features));
    }
    for (key, values) in [
        ("dependencies", dependencies),
        ("event_publications", publications),
        ("event_subscriptions", subscriptions),
        ("ready_signals", signals),
    ] {
        if !values.is_empty() {
            table.insert(key.into(), bmux_toml::Value::Array(values));
        }
    }
    Ok(())
}

fn keybindings(table: &mut bmux_toml::Table, package: &Package) {
    let mut maps: BTreeMap<&str, bmux_toml::Table> = BTreeMap::new();
    for binding in &package.surface.keybindings {
        maps.entry(binding.scope.as_str()).or_default().insert(
            binding.key.clone(),
            binding.action_string(&package.id).into(),
        );
    }
    if !maps.is_empty() {
        table.insert(
            "keybindings".into(),
            bmux_toml::Value::Table(
                maps.into_iter()
                    .map(|(scope, map)| (scope.to_string(), bmux_toml::Value::Table(map)))
                    .collect(),
            ),
        );
    }
}

/// `[[extensions]]` from `contribute` statements: the extension point id
/// and the contribution data encoded exactly as the runtime encodes the
/// generated `Data` value (typed-stable `bmux_codec`).
fn extensions(set: &PackageSet, package: &Package) -> Result<Vec<bmux_toml::Value>, Error> {
    package
        .contributions
        .iter()
        .map(|contribution| {
            let reference = &contribution.extension_point;
            let owner = match &reference.import {
                None => package,
                Some(alias) => set.imported(package, alias).ok_or_else(|| {
                    manifest_error(format!(
                        "contribution names import `{alias}`, whose schema was not supplied"
                    ))
                })?,
            };
            let point = owner
                .extension_points
                .iter()
                .find(|point| point.name == reference.name && point.version == reference.version)
                .ok_or_else(|| {
                    manifest_error(format!(
                        "contribution names unknown extension point `{}@{}`",
                        reference.name, reference.version
                    ))
                })?;
            let payload = contribution_payload(owner, &point.data, &contribution.values)?;
            let mut entry = bmux_toml::Table::new();
            entry.insert("extension_point".into(), point.id(&owner.id).into());
            entry.insert(
                "payload".into(),
                bmux_toml::Value::Array(
                    payload
                        .into_iter()
                        .map(|byte| i64::from(byte).into())
                        .collect(),
                ),
            );
            Ok(bmux_toml::Value::Table(entry))
        })
        .collect()
}

/// Encode contribution literals as the extension point's generated `Data`;
/// `owner` is the extension point's package, whose `enum`s case literals
/// name.
///
/// # Errors
///
/// Returns an error when a value does not fit its declared field type or
/// the type has no compile-time literal encoding.
pub fn contribution_payload(
    owner: &Package,
    fields: &[crate::ir::Field],
    values: &[(String, Literal)],
) -> Result<Vec<u8>, Error> {
    bmux_codec::to_typed_vec(&ContributionData {
        owner,
        fields,
        values,
    })
    .map_err(|error| manifest_error(format!("contribution data does not encode: {error}")))
}

struct ContributionData<'a> {
    owner: &'a Package,
    fields: &'a [crate::ir::Field],
    values: &'a [(String, Literal)],
}

impl serde::Serialize for ContributionData<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let literal = |field: &crate::ir::Field| {
            self.values
                .iter()
                .find(|(name, _)| *name == field.name)
                .map(|(_, literal)| literal)
        };
        // The generated `Data` leaves an unset optional field off the wire.
        let omitted = |field: &crate::ir::Field| field.omits_absent() && literal(field).is_none();
        let written = self.fields.iter().filter(|field| !omitted(field)).count();
        let mut data = serializer.serialize_struct("Data", written)?;
        for field in self.fields {
            // The generated field name, which serde writes as the key. Keys
            // must be `'static`; this runs once per field at compile time.
            let key: &'static str = Box::leak(field.name.replace(['-', '.'], "_").into_boxed_str());
            if omitted(field) {
                data.skip_field(key)?;
                continue;
            }
            let literal = literal(field);
            data.serialize_field(
                key,
                &LiteralValue {
                    owner: self.owner,
                    ty: &field.ty,
                    literal,
                },
            )?;
        }
        data.end()
    }
}

struct LiteralValue<'a> {
    owner: &'a Package,
    ty: &'a Type,
    literal: Option<&'a Literal>,
}

/// The case `case` of `owner`'s enum `reference` names: its index and the
/// name the generated Rust enum serializes it under (serde `snake_case` of
/// the `PascalCase` variant).
fn enum_case(
    owner: &Package,
    reference: &crate::ir::TypeRef,
    case: &str,
) -> Option<(u32, &'static str, &'static str)> {
    let crate::ir::RefScope::Interface(interface) = &reference.scope else {
        return None;
    };
    let cases = owner
        .find_interface(interface, None)?
        .items
        .iter()
        .find_map(|item| match item {
            crate::ir::Item::Type(def) if def.name == reference.name => match &def.kind {
                crate::ir::TypeDefKind::Enum { cases } => Some(cases),
                _ => None,
            },
            _ => None,
        })?;
    let index = cases.iter().position(|candidate| candidate.name == case)?;
    let mut variant = String::new();
    for (position, ch) in crate::codegen_rust::pascal_case(case).chars().enumerate() {
        if ch.is_uppercase() && position > 0 {
            variant.push('_');
        }
        variant.extend(ch.to_lowercase());
    }
    // Serde names are `'static`; this runs once per literal at compile time.
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    Some((
        u32::try_from(index).ok()?,
        leak(crate::codegen_rust::pascal_case(&reference.name)),
        leak(variant),
    ))
}

impl serde::Serialize for LiteralValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use crate::ir::Primitive;
        use serde::ser::{Error as _, SerializeSeq};
        fn int<T: TryFrom<u64>, E: serde::ser::Error>(value: u64) -> Result<T, E> {
            T::try_from(value).map_err(|_| E::custom(format!("{value} is out of range")))
        }
        let Some(literal) = self.literal else {
            return match self.ty {
                Type::Option(_) => serializer.serialize_none(),
                _ => Err(S::Error::custom("a required field has no value")),
            };
        };
        match (self.ty, literal) {
            (Type::Option(inner), _) => serializer.serialize_some(&LiteralValue {
                owner: self.owner,
                ty: inner,
                literal: Some(literal),
            }),
            (Type::Ref(reference), Literal::Case(case)) => {
                let (index, name, variant) =
                    enum_case(self.owner, reference, case).ok_or_else(|| {
                        S::Error::custom(format!(
                            "`{case}` is not a case of enum `{}`",
                            reference.name
                        ))
                    })?;
                serializer.serialize_unit_variant(name, index, variant)
            }
            (Type::List(inner), Literal::List(items)) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&LiteralValue {
                        owner: self.owner,
                        ty: inner,
                        literal: Some(item),
                    })?;
                }
                seq.end()
            }
            (Type::Primitive(Primitive::String), Literal::String(value)) => {
                serializer.serialize_str(value)
            }
            (Type::Primitive(Primitive::Char), Literal::String(value)) => {
                let mut chars = value.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) => serializer.serialize_char(ch),
                    _ => Err(S::Error::custom("a char literal is one character")),
                }
            }
            (Type::Primitive(Primitive::Bool), Literal::Bool(value)) => {
                serializer.serialize_bool(*value)
            }
            (Type::Primitive(primitive), Literal::Int(value)) => match primitive {
                Primitive::U8 => serializer.serialize_u8(int(*value)?),
                Primitive::U16 => serializer.serialize_u16(int(*value)?),
                Primitive::U32 => serializer.serialize_u32(int(*value)?),
                Primitive::U64 => serializer.serialize_u64(*value),
                // `bmux_plugin_sdk::U128` is its decimal string.
                Primitive::U128 => serializer.collect_str(value),
                Primitive::I8 => serializer.serialize_i8(int(*value)?),
                Primitive::I16 => serializer.serialize_i16(int(*value)?),
                Primitive::I32 => serializer.serialize_i32(int(*value)?),
                Primitive::I64 => serializer.serialize_i64(int(*value)?),
                _ => Err(S::Error::custom(
                    "an integer literal needs an integer field",
                )),
            },
            _ => Err(S::Error::custom(
                "the field type has no compile-time literal encoding",
            )),
        }
    }
}

/// The contracts of every operation interface the package's world
/// provides, for generic callers that hold JSON (`crate::json_bridge`):
/// one shared closure of wire definitions and the interfaces it describes.
/// Interfaces without operations, and those whose identity does not
/// resolve, are left out; `None` when nothing is left.
///
/// # Errors
///
/// As [`world_declarations`].
pub fn service_schemas(
    set: &PackageSet,
    package: &Package,
) -> Result<Option<crate::json_bridge::ContractSet>, Error> {
    let world = single_world(package)?;
    let mut roots: Vec<(&Package, &crate::ir::Interface)> = Vec::new();
    for item in &world.items {
        let WorldItem::Provide { interface, .. } = item else {
            continue;
        };
        let owner = match &interface.import {
            None => package,
            Some(alias) => set.imported(package, alias).ok_or_else(|| {
                manifest_error(format!(
                    "world `{}` names import `{alias}`, whose schema was not supplied",
                    world.name
                ))
            })?,
        };
        let Some(iface) = owner.find_interface(&interface.name, interface.version) else {
            continue;
        };
        let operations = matches!(
            iface.service_kind(),
            Some(ServiceKind::Query | ServiceKind::Command)
        );
        if operations
            && !roots
                .iter()
                .any(|(_, existing)| existing.wire_id() == iface.wire_id())
            && !crate::canonical::interface_identity(set, owner, iface).is_empty()
        {
            roots.push((owner, iface));
        }
    }
    if roots.is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::json_bridge::ContractSet {
        interfaces: roots
            .iter()
            .map(|(owner, iface)| (iface.wire_id(), owner.id.clone()))
            .collect(),
        packages: crate::json_bridge::contract_closure(set, &roots),
    }))
}

/// Generate the complete plugin manifest TOML from the package's BPDL
/// declarations and the implementing crate's release metadata.
///
/// # Errors
///
/// Returns an error when the package declares no `component` with a
/// `name`, has no world or several, or when a world entry or contribution
/// cannot be resolved through `set`.
pub fn generate(set: &PackageSet, package: &Package, release: &Release) -> Result<String, Error> {
    render(package, &table(set, package, release)?)
}

/// How a process plugin that calls its host (`process_protocol = 2`) is
/// started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    /// The program, looked up in the plugin's directory and then in `PATH`.
    pub entry: String,
    /// Its arguments.
    pub args: Vec<String>,
}

/// As [`generate`], for a process plugin: the manifest is complete, ready to
/// be its `plugin.toml`.
///
/// # Errors
///
/// As [`generate`].
pub fn generate_process(
    set: &PackageSet,
    package: &Package,
    release: &Release,
    process: &ProcessEntry,
) -> Result<String, Error> {
    let mut table = table(set, package, release)?;
    table.insert("runtime".into(), "process".into());
    table.insert("entry".into(), process.entry.clone().into());
    if !process.args.is_empty() {
        table.insert("entry_args".into(), strings(&process.args));
    }
    table.insert("process_persistent_worker".into(), true.into());
    table.insert("process_protocol".into(), 2.into());
    render(package, &table)
}

fn render(package: &Package, table: &bmux_toml::Table) -> Result<String, Error> {
    let body = bmux_toml::to_string(table)
        .map_err(|error| manifest_error(format!("failed to render manifest TOML: {error}")))?;
    Ok(format!(
        "# Generated from BPDL package `{}`. Do not edit.\n{body}",
        package.id
    ))
}

fn table(
    set: &PackageSet,
    package: &Package,
    release: &Release,
) -> Result<bmux_toml::Table, Error> {
    let mut table = bmux_toml::Table::new();
    component_settings(&mut table, package, release)?;
    world_settings(&mut table, package)?;
    keybindings(&mut table, package);
    claim_cli(&mut table, package);
    let declarations = world_declarations(set, package)?;
    let mut insert = |key: &str, values: &[String]| {
        if !values.is_empty() {
            table.insert(key.to_string(), strings(values));
        }
    };
    insert("provided_capabilities", &declarations.provided_capabilities);
    insert("required_capabilities", &declarations.required_capabilities);
    insert("optional_capabilities", &declarations.optional_capabilities);
    if !declarations.services.is_empty() {
        let services = declarations.services.iter().map(service_table).collect();
        table.insert("services".into(), bmux_toml::Value::Array(services));
    }
    if !declarations.contracts.is_empty() {
        let contracts = declarations
            .contracts
            .iter()
            .map(|contract| {
                let mut entry = bmux_toml::Table::new();
                entry.insert("interface_id".into(), contract.interface_id.clone().into());
                entry.insert("major".into(), i64::from(contract.major).into());
                entry.insert("minor".into(), i64::from(contract.minor).into());
                bmux_toml::Value::Table(entry)
            })
            .collect();
        table.insert("contracts".into(), bmux_toml::Value::Array(contracts));
    }
    let commands: Vec<bmux_toml::Value> = typed_commands(package)
        .chain(package.surface.cli_commands.iter().map(cli_command))
        .collect();
    if !commands.is_empty() {
        table.insert("commands".into(), bmux_toml::Value::Array(commands));
    }
    let extensions = extensions(set, package)?;
    if !extensions.is_empty() {
        table.insert("extensions".into(), bmux_toml::Value::Array(extensions));
    }
    if let Some(schemas) = service_schemas(set, package)? {
        let mut entry = bmux_toml::Table::new();
        entry.insert(
            "interfaces".into(),
            bmux_toml::Value::Array(
                schemas
                    .interfaces
                    .iter()
                    .map(|(interface, owner)| {
                        bmux_toml::Value::Array(vec![
                            interface.clone().into(),
                            owner.clone().into(),
                        ])
                    })
                    .collect(),
            ),
        );
        entry.insert("packages".into(), schemas.packages_json().into());
        table.insert("service_schemas".into(), bmux_toml::Value::Table(entry));
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(source: &str) -> Package {
        crate::ir::lower(&crate::compile(source).expect("schema"))
    }

    fn release() -> Release {
        Release {
            version: "1.2.3".into(),
        }
    }

    fn manifest(source: &str) -> bmux_toml::Table {
        let text = generate(&PackageSet::new(), &package(source), &release()).expect("manifest");
        bmux_toml::from_str(&text).expect("valid TOML")
    }

    const API: &str = "plugin acme.files version 1;
        capability READ = acme.files.read;
        capability WRITE = acme.files.write;
        @capability(READ) interface state { @reentrant query get() -> u32; query list() -> u32; }
        @capability(WRITE) @interface-version(2) interface edit { command touch() -> unit; }
        interface changes { record e { n: u32 } events e; }
        world files {
            provide state;
            provide edit@2;
            provide changes capability acme.files.read;
            provide opaque legacy: command capability acme.files.write;
            provide capability acme.files.admin;
            require capability acme.storage;
            require optional capability acme.spawn;
        }
        component { name \"Files\"; bundled-only \"opens sockets\"; }
        keybinding runtime \"f\" = \"open\";";

    #[test]
    fn a_process_plugins_manifest_says_how_it_is_started() {
        let package = package(API);
        let process = ProcessEntry {
            entry: "python3".into(),
            args: vec!["plugin.py".into()],
        };
        let text =
            generate_process(&PackageSet::new(), &package, &release(), &process).expect("manifest");
        let mut manifest: bmux_toml::Table = bmux_toml::from_str(&text).expect("valid TOML");
        for (key, value) in [
            ("runtime", bmux_toml::Value::from("process")),
            ("entry", "python3".into()),
            ("entry_args", strings(&process.args)),
            ("process_persistent_worker", true.into()),
            ("process_protocol", 2.into()),
        ] {
            assert_eq!(manifest.remove(key), Some(value), "{key}");
        }
        assert_eq!(manifest, self::manifest(API));
    }

    #[test]
    fn manifests_carry_operation_contracts_for_json_callers() {
        let package = package(API);
        let text = generate(&PackageSet::new(), &package, &release()).expect("manifest");
        let value: bmux_toml::Table = bmux_toml::from_str(&text).expect("valid TOML");
        let ids = value["service_schemas"]["interfaces"]
            .as_array()
            .expect("schemas")
            .iter()
            .map(|entry| entry[0].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        // Events-only and opaque services have no operations to describe.
        assert_eq!(ids, ["state", "edit/v2"]);
        let edit = crate::json_bridge::manifest_service(&text, "edit/v2").expect("edit");
        assert_eq!(edit.capability, "acme.files.write");
        assert_eq!(edit.kind, ServiceKind::Command);
        let set = PackageSet::new();
        let iface = package.find_interface("edit", Some(2)).unwrap();
        assert_eq!(
            edit.contract,
            crate::canonical::interface_identity(&set, &package, iface)
        );
        assert!(crate::json_bridge::manifest_service(&text, "changes").is_err());
        assert!(crate::json_bridge::manifest_service(&text, "legacy").is_err());
    }

    #[test]
    fn services_carry_access_classes() {
        let value = manifest(
            "plugin acme.files version 1;
            capability READ = acme.files.read;
            @capability(READ) @access(observe) interface state {
                query get() -> u32;
                @access(owner-local) query keys() -> u32;
            }
            @capability(READ) interface bare { query get() -> u32; }
            world files { provide state; provide bare; }
            component { name \"Files\"; }",
        );
        let services = value["services"].as_array().expect("services");
        assert_eq!(services[0]["access"].as_str(), Some("observe"));
        assert_eq!(
            services[0]["operation_access"]["keys"].as_str(),
            Some("owner-local")
        );
        assert!(services[1].get("access").is_none());
        assert!(services[1].get("operation_access").is_none());
    }

    #[test]
    fn generates_every_contract_key_from_the_world() {
        let value = manifest(API);
        assert_eq!(value["id"].as_str(), Some("acme.files"));
        assert_eq!(value["name"].as_str(), Some("Files"));
        // The release version comes from the implementing crate.
        assert_eq!(value["version"].as_str(), Some("1.2.3"));
        assert_eq!(value["component_roles"], strings(&["backend".into()]));
        assert_eq!(value["bundled_only"].as_str(), Some("opens sockets"));
        assert!(!value.contains_key("live_reload"), "opt-in only");
        assert!(!value.contains_key("exact_host"), "opt-in only");
        assert!(!value.contains_key("live_settings"), "opt-in only");
        assert_eq!(
            value["provided_capabilities"],
            strings(&[
                "acme.files.read".into(),
                "acme.files.write".into(),
                "acme.files.admin".into()
            ])
        );
        assert_eq!(
            value["required_capabilities"],
            strings(&["acme.storage".into()])
        );
        assert_eq!(
            value["optional_capabilities"],
            strings(&["acme.spawn".into()])
        );
        let services = value["services"].as_array().expect("services");
        assert_eq!(services.len(), 4);
        assert_eq!(services[0]["interface_id"].as_str(), Some("state"));
        assert_eq!(services[0]["kind"].as_str(), Some("query"));
        assert_eq!(
            services[0]["reentrant_operations"],
            strings(&["get".into()])
        );
        assert_eq!(services[1]["interface_id"].as_str(), Some("edit/v2"));
        assert_eq!(services[2]["kind"].as_str(), Some("event"));
        assert_eq!(services[3]["interface_id"].as_str(), Some("legacy"));
        let contracts = value["contracts"].as_array().expect("contracts");
        assert_eq!(contracts.len(), 4);
        assert_eq!(contracts[1]["major"].as_integer(), Some(2));
        assert_eq!(value["keybindings"]["runtime"]["f"].as_str(), Some("open"));
    }

    #[test]
    fn a_manifest_needs_a_named_component_and_one_world() {
        for source in [
            "plugin acme.files version 1; world files {}",
            "plugin acme.files version 1; world files {} component { roles backend; }",
            "plugin acme.files version 1; component { name \"Files\"; }",
        ] {
            assert!(
                generate(&PackageSet::new(), &package(source), &release()).is_err(),
                "accepted {source}"
            );
        }
    }

    #[test]
    fn each_provider_of_a_provider_scoped_interface_routes_its_own_capability() {
        let mut set = PackageSet::new();
        set.insert(package(
            "plugin acme.input version 1;
             @provider-scoped interface input { command handle(n: u32) -> u32; }",
        ));
        for (plugin, capability) in [
            ("acme.one", "acme.one.input"),
            ("acme.two", "acme.two.input"),
        ] {
            let declarations = world_declarations(
                &set,
                &package(&format!(
                    "plugin {plugin} version 1; import input = acme.input;
                     world w {{ provide input.input capability {capability}; }}"
                )),
            )
            .expect("declarations");
            assert_eq!(declarations.services.len(), 1);
            assert_eq!(declarations.services[0].interface_id, "input");
            assert_eq!(declarations.services[0].capability, capability);
            assert_eq!(declarations.provided_capabilities, [capability]);
        }
    }

    #[test]
    fn worlds_resolve_imported_interfaces_through_the_package_set() {
        let mut set = PackageSet::new();
        set.insert(package(API));
        let plugin = package(
            "plugin acme.viewer version 1; import files = acme.files;
             world viewer { provide files.state; require files.edit@2; require optional files.state; }",
        );
        let declarations = world_declarations(&set, &plugin).expect("declarations");
        assert_eq!(declarations.services[0].capability, "acme.files.read");
        assert_eq!(declarations.required_capabilities, ["acme.files.write"]);
        assert_eq!(declarations.optional_capabilities, ["acme.files.read"]);
        assert!(world_declarations(&PackageSet::new(), &plugin).is_err());
    }

    #[test]
    fn plugin_commands_generate_command_declarations() {
        let value = manifest(
            "plugin example.hello version 1; world hello {}
             component { name \"Hello\"; }
             /// Greets someone.
             command hello(/// Who to greet.
             name: string?, count: u32, loud: bool, tags: list<string>) title \"Say hello\";",
        );
        // The CLI path of every typed command is owned.
        assert_eq!(
            value["owns_paths"],
            bmux_toml::Value::Array(vec![bmux_toml::Value::Array(vec!["hello".into()])])
        );
        let command = &value["commands"].as_array().unwrap()[0];
        assert_eq!(command["summary"].as_str(), Some("Say hello"));
        let arguments = command["arguments"].as_array().unwrap();
        assert_eq!(arguments[0]["summary"].as_str(), Some("Who to greet."));
        assert!(arguments[0].get("required").is_none());
        assert_eq!(arguments[1]["kind"].as_str(), Some("integer"));
        assert_eq!(arguments[1]["required"].as_bool(), Some(true));
        assert_eq!(arguments[2]["kind"].as_str(), Some("boolean"));
        assert_eq!(arguments[3]["multiple"].as_bool(), Some(true));
    }

    const SURFACE: &str = "plugin acme.files version 1;
        world files {
            provide feature acme.files;
            provide signal indexed \"The index is built.\";
            require plugin acme.storage \">=1.0\";
            require optional plugin acme.spawn;
            publish \"acme.files/changes\" state forward;
            publish \"acme.files/internal\";
            publish \"acme.files/presentation-stream\" stream forward;
            subscribe \"acme.core/started\", \"acme.core/stopped\";
        }
        component {
            name \"Files\";
            roles backend frontend;
            execution native-fast;
            native-abi \"1.1\";
            disabled-by-default;
            live-reload;
            exact-host;
            live-settings;
        }
        cli-shared-namespace server;
        @access(input)
        cli-command open-file \"Open a file\" {
            alias file open;
            accepts-repeat;
            option mode: choice values(\"read\", \"write\") default \"read\" short \"m\";
            positional 0 path: path required value-name \"PATH\";
            arg rest: string multiple trailing-var-arg allow-hyphen-values;
        }
        cli-command server-files \"Serve files\" {
            path server files;
            execution caller-process;
            host-instance;
            owns-terminal;
            hidden;
        }
        cli-command server-plumbing \"Plumbing\" {
            internal;
        }
        cli-help \"file\" { summary \"File commands\"; order 2; }
        keybinding runtime \"o\" = open-file \"--mode write\";
        keybinding global \"ctrl+o\" = open-file;";

    #[test]
    fn component_world_and_cli_declarations_generate_their_keys() {
        let value = manifest(SURFACE);
        assert_eq!(
            value["component_roles"],
            strings(&["backend".into(), "frontend".into()])
        );
        assert_eq!(value["execution_class"].as_str(), Some("native_fast"));
        assert_eq!(value["native_abi"]["minimum"].as_str(), Some("1.1"));
        assert_eq!(value["enabled_by_default"].as_bool(), Some(false));
        assert_eq!(value["live_reload"].as_bool(), Some(true));
        assert_eq!(value["exact_host"].as_bool(), Some(true));
        assert_eq!(value["live_settings"].as_bool(), Some(true));
        assert_eq!(value["provided_features"], strings(&["acme.files".into()]));
        assert_eq!(
            value["ready_signals"][0]["description"].as_str(),
            Some("The index is built.")
        );
        let dependencies = value["dependencies"].as_array().unwrap();
        assert_eq!(dependencies[0]["version_req"].as_str(), Some(">=1.0"));
        assert!(dependencies[0].get("required").is_none());
        assert_eq!(dependencies[1]["required"].as_bool(), Some(false));
        let publications = value["event_publications"].as_array().unwrap();
        assert_eq!(publications[0]["delivery"].as_str(), Some("state"));
        assert_eq!(
            publications[0]["forward_to_streaming_clients"].as_bool(),
            Some(true)
        );
        assert_eq!(publications[1]["delivery"].as_str(), Some("broadcast"));
        assert_eq!(publications[2]["delivery"].as_str(), Some("stream"));
        assert_eq!(
            value["event_subscriptions"][0]["kinds"],
            strings(&["acme.core/started".into(), "acme.core/stopped".into()])
        );
        // Ownership: namespaces of every path, exact paths under shared ones.
        assert_eq!(
            value["owns_namespaces"],
            strings(&["file".into(), "open-file".into()])
        );
        assert_eq!(
            value["owns_paths"],
            bmux_toml::Value::Array(vec![strings(&["server".into(), "files".into()])])
        );
        assert_eq!(value["cli_help"]["file"]["order"].as_integer(), Some(2));
        assert_eq!(
            value["keybindings"]["runtime"]["o"].as_str(),
            Some("plugin:acme.files:open-file --mode write")
        );
        assert_eq!(
            value["keybindings"]["global"]["ctrl+o"].as_str(),
            Some("plugin:acme.files:open-file")
        );
        let commands = value["commands"].as_array().unwrap();
        assert_eq!(commands[0]["access"].as_str(), Some("input"));
        assert_eq!(commands[0]["accepts_repeat"].as_bool(), Some(true));
        assert_eq!(commands[0]["expose_in_cli"].as_bool(), Some(true));
        assert!(commands[0].get("host_instance").is_none());
        assert_eq!(commands[1]["host_instance"].as_bool(), Some(true));
        assert!(commands[0].get("owns_terminal").is_none());
        assert_eq!(commands[1]["owns_terminal"].as_bool(), Some(true));
        let arguments = commands[0]["arguments"].as_array().unwrap();
        assert_eq!(arguments[0]["long"].as_str(), Some("mode"));
        assert_eq!(arguments[0]["short"].as_str(), Some("m"));
        assert_eq!(arguments[0]["default_value"].as_str(), Some("read"));
        assert_eq!(arguments[1]["position"].as_integer(), Some(0));
        assert!(arguments[1].get("long").is_none());
        assert!(arguments[2].get("long").is_none() && arguments[2].get("position").is_none());
        assert_eq!(arguments[2]["trailing_var_arg"].as_bool(), Some(true));
        assert_eq!(
            commands[1]["path"],
            strings(&["server".into(), "files".into()])
        );
        assert_eq!(commands[1]["execution"].as_str(), Some("caller_process"));
        assert_eq!(commands[1]["expose_in_cli"].as_bool(), Some(false));
        assert!(commands[1].get("internal").is_none());
        assert_eq!(commands[2]["internal"].as_bool(), Some(true));
        assert_eq!(commands[2]["expose_in_cli"].as_bool(), Some(false));
    }

    #[test]
    fn contributions_encode_like_the_generated_data_type() {
        // As generated: an unset optional field is left off the wire.
        #[derive(serde::Serialize)]
        struct Data {
            id: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            order: Option<u32>,
            tags: Vec<String>,
            enabled: bool,
        }
        let mut set = PackageSet::new();
        set.insert(package(
            "plugin acme.host version 1;
             extension-point panel version 1 {
                 data { id: string, order: u32?, tags: list<string>, enabled: bool }
             }",
        ));
        let plugin = package(
            "plugin acme.files version 1; import host = acme.host;
             world files {}
             component { name \"Files\"; }
             contribute host.panel@1 { id: \"files\", tags: [\"a\", \"b\"], enabled: true }",
        );
        let text = generate(&set, &plugin, &release()).expect("manifest");
        let value: bmux_toml::Table = bmux_toml::from_str(&text).unwrap();
        let extension = &value["extensions"].as_array().unwrap()[0];
        assert_eq!(
            extension["extension_point"].as_str(),
            Some("acme.host.panel/v1")
        );
        let payload: Vec<u8> = extension["payload"]
            .as_array()
            .unwrap()
            .iter()
            .map(|byte| u8::try_from(byte.as_integer().unwrap()).unwrap())
            .collect();
        let expected = bmux_codec::to_typed_vec(&Data {
            id: "files".into(),
            order: None,
            tags: vec!["a".into(), "b".into()],
            enabled: true,
        })
        .unwrap();
        assert_eq!(payload, expected);
        // An imported point whose schema was not supplied cannot be encoded.
        assert!(generate(&PackageSet::new(), &plugin, &release()).is_err());
    }

    #[test]
    fn contributions_encode_enum_cases_like_the_generated_enum() {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        enum Phase {
            #[allow(dead_code)]
            Early,
            LateStage,
        }
        #[derive(serde::Serialize)]
        struct Data {
            phase: Option<Phase>,
            first: Phase,
        }
        let mut set = PackageSet::new();
        set.insert(package(
            "plugin acme.host version 1;
             interface host-types { enum phase { early, late-stage } }
             extension-point stage version 1 {
                 data { phase: host-types.phase?, first: host-types.phase }
             }",
        ));
        let plugin = package(
            "plugin acme.files version 1; import host = acme.host;
             world files {}
             component { name \"Files\"; }
             contribute host.stage@1 { phase: late-stage, first: late-stage }",
        );
        let text = generate(&set, &plugin, &release()).expect("manifest");
        let value: bmux_toml::Table = bmux_toml::from_str(&text).unwrap();
        let payload: Vec<u8> = value["extensions"].as_array().unwrap()[0]["payload"]
            .as_array()
            .unwrap()
            .iter()
            .map(|byte| u8::try_from(byte.as_integer().unwrap()).unwrap())
            .collect();
        let expected = bmux_codec::to_typed_vec(&Data {
            phase: Some(Phase::LateStage),
            first: Phase::LateStage,
        })
        .unwrap();
        assert_eq!(payload, expected);

        let unknown = package(
            "plugin acme.files version 1; import host = acme.host;
             world files {}
             component { name \"Files\"; }
             contribute host.stage@1 { first: never }",
        );
        assert!(generate(&set, &unknown, &release()).is_err());
    }
}
