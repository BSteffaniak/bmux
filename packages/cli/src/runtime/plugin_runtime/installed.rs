//! The plugins a person installed on this machine.
//!
//! An installed plugin runs because it was installed, unless the configuration
//! disables it. It never stands in the way of the others: one that is damaged,
//! was built for another bmux, or does not work with the rest is left out and
//! reported, where a broken plugin the configuration names stops bmux.
use super::{
    PluginCommandRegistry, available_capability_providers, available_service_descriptors,
    effective_enabled_plugins,
};
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context, Result};
use bmux_plugin::{InstalledPlugin, PluginRegistry, RegisteredPlugin};
use bmux_plugin_sdk::definition::ComponentRole;
use std::collections::BTreeMap;
use switchy_log::warn;

/// Why installed plugins were left out, by plugin id.
pub(in crate::runtime) type Problems = BTreeMap<String, String>;

/// Add the installed plugins that can run to `registry`.
pub(super) fn register(
    registry: &mut PluginRegistry,
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Problems {
    let root = paths.installed_plugins_dir();
    let found = match bmux_plugin::discover_installed_plugins(&root) {
        Ok(found) => found,
        Err(error) => {
            warn!(%error, "installed plugins cannot be read");
            return Problems::new();
        }
    };
    let mut problems = Problems::new();
    let mut usable = BTreeMap::new();
    for (id, plugin) in found {
        let plugin = plugin
            .map_err(|error| error.to_string())
            .and_then(|plugin| usable_plugin(registry, &plugin));
        match plugin {
            Ok(Some(plugin)) => {
                usable.insert(id, plugin);
            }
            Ok(None) => {}
            Err(reason) => {
                problems.insert(id, reason);
            }
        }
    }
    add(registry, config, usable, &mut problems);
    for (plugin_id, reason) in &problems {
        warn!(plugin_id, reason, "installed plugin left out");
    }
    problems
}

/// Bundled plugins that act for a person: what they ask for, a person asked for. An installed
/// plugin never stands in for one, not even in a bmux built without it.
const FOR_A_PERSON: [&str; 2] = [
    "bmux.marketplace",
    crate::runtime::plugin_kernel::PLUGIN_CLI,
];

/// Whether an installed plugin may have this id.
fn may_use(registry: &PluginRegistry, plugin_id: &str) -> std::result::Result<(), String> {
    if registry.get(plugin_id).is_some() {
        return Err("bmux already has a plugin with this id, which is used instead".to_string());
    }
    if FOR_A_PERSON.contains(&plugin_id) {
        return Err("this id belongs to a part of bmux".to_string());
    }
    Ok(())
}

/// The plugin to register, or `None` when none of its versions is active.
fn usable_plugin(
    registry: &PluginRegistry,
    plugin: &InstalledPlugin,
) -> std::result::Result<Option<RegisteredPlugin>, String> {
    if plugin.active.is_empty() {
        return Ok(None);
    }
    may_use(registry, &plugin.plugin_id)?;
    plugin.check_compatibility()?;
    RegisteredPlugin::from_installed(&plugin.active)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Add as many of `plugins` as work together with those in `registry`.
fn add(
    registry: &mut PluginRegistry,
    config: &BmuxConfig,
    mut plugins: BTreeMap<String, RegisteredPlugin>,
    problems: &mut Problems,
) {
    if plugins.is_empty() {
        return;
    }
    let mut all = registry.clone();
    if plugins
        .values()
        .try_for_each(|plugin| all.register(plugin.clone()))
        .is_ok()
        && check(config, &all).is_ok()
    {
        *registry = all;
        return;
    }
    // Something does not fit. Add them one at a time; one that needs another
    // fits once that one is there.
    loop {
        let mut added = Vec::new();
        for (id, plugin) in &plugins {
            let mut with = registry.clone();
            let result = with
                .register(plugin.clone())
                .map_err(bmux_error::Error::from)
                .and_then(|()| check(config, &with));
            match result {
                Ok(_) => {
                    *registry = with;
                    problems.remove(id);
                    added.push(id.clone());
                }
                Err(error) => {
                    problems.insert(id.clone(), format!("{error:#}"));
                }
            }
        }
        if added.is_empty() {
            return;
        }
        plugins.retain(|id, _| !added.contains(id));
    }
}

/// Whether the enabled plugins of `registry` work together: what would stop
/// every bmux process if it failed there.
///
/// Returns the commands they have together.
pub(in crate::runtime) fn check(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Result<PluginCommandRegistry> {
    let enabled = effective_enabled_plugins(config, registry);
    registry.activation_order_for(&enabled)?;
    available_capability_providers(config, registry)?;
    available_service_descriptors(config, registry)?;
    let mut commands = config.clone();
    commands.plugins.enabled = enabled;
    PluginCommandRegistry::build(&commands, registry).context("the commands of two plugins collide")
}

/// Whether bmux can start with `config` and the plugins of `registry`: [`check`], and their
/// commands next to bmux's own.
pub(in crate::runtime) fn can_start(config: &BmuxConfig, registry: &PluginRegistry) -> Result<()> {
    crate::runtime::cli_parse::command_tree(&check(config, registry)?).map(|_| ())
}

/// Whether `plugin` has a part that a server runs.
pub(super) fn has_backend(plugin: &RegisteredPlugin) -> bool {
    plugin.has_component(ComponentRole::Backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::PluginManifest;
    use std::fmt::Write as _;

    fn plugin(id: &str, needs: &[&str]) -> (String, RegisteredPlugin) {
        let mut text = format!(
            "id = {id:?}\nname = {id:?}\nversion = \"1.0.0\"\nentry = \"/lib.so\"\ncomponent_roles = [\"backend\"]\n"
        );
        for needed in needs {
            write!(
                text,
                "\n[[dependencies]]\nplugin_id = {needed:?}\nversion_req = \"^1\"\nrequired = true\n"
            )
            .expect("write to a string");
        }
        let manifest = PluginManifest::from_toml_str(&text).expect("manifest");
        let plugin = RegisteredPlugin {
            search_root: "/".into(),
            manifest_path: "/plugin.toml".into(),
            declaration: manifest.to_declaration().expect("declaration"),
            manifest,
            bundled_static: false,
            installed: true,
            frontend: None,
        };
        (id.to_string(), plugin)
    }

    #[test]
    fn an_installed_plugin_does_not_stand_in_for_one_that_acts_for_a_person() {
        // A bmux built without them, or none of its plugins on.
        let registry = PluginRegistry::new();
        for id in FOR_A_PERSON {
            let refused = may_use(&registry, id).expect_err(id);
            assert_eq!(refused, "this id belongs to a part of bmux");
        }
        let mut registry = PluginRegistry::new();
        for plugin in FOR_A_PERSON.map(|id| plugin(id, &[]).1) {
            registry.register(plugin).expect("registers");
        }
        for id in FOR_A_PERSON {
            let refused = may_use(&registry, id).expect_err(id);
            assert!(refused.contains("is used instead"), "{refused}");
        }
    }

    #[test]
    fn a_plugin_that_does_not_fit_leaves_the_others_alone() {
        let plugins = BTreeMap::from([
            plugin("a.needs-b", &["b.plain"]),
            plugin("b.plain", &[]),
            plugin("c.needs-absent", &["d.absent"]),
            plugin("e.needs-c", &["c.needs-absent"]),
        ]);
        let mut registry = PluginRegistry::new();
        let mut problems = Problems::new();
        add(
            &mut registry,
            &BmuxConfig::default(),
            plugins,
            &mut problems,
        );
        let mut ids = registry
            .iter()
            .map(|plugin| plugin.manifest.id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["a.needs-b", "b.plain"]);
        assert_eq!(
            problems.keys().collect::<Vec<_>>(),
            ["c.needs-absent", "e.needs-c"]
        );
    }
}
