//! Checks the declarations of the whole command tree bmux parses, bundled
//! plugin commands included, so a new clash between flags or command names
//! fails here instead of silently resolving to the first declaration.

use super::cli_parse::command_tree;
use super::plugin_commands::PluginCommandRegistry;
use super::plugin_runtime::bundled_command_inputs;

/// Clashes the shipped tree already has. Parsing resolves each to the first
/// declaration, as release builds always did: `-h` means `--host`, and the
/// command's own `--target` shadows the global one.
const KNOWN_CLASHES: &[&str] = &[
    "bmux cluster up: -h is declared by both 'host' and 'help'",
    "bmux cluster events: --target is declared by both 'target' and 'connection_target'",
    "bmux cluster pane new: -h is declared by both 'host' and 'help'",
    "bmux cluster pane move: -h is declared by both 'host' and 'help'",
    "bmux cluster-up: -h is declared by both 'host' and 'help'",
    "bmux cluster-events: --target is declared by both 'target' and 'connection_target'",
    "bmux cluster-pane-new: -h is declared by both 'host' and 'help'",
    "bmux cluster-pane-move: -h is declared by both 'host' and 'help'",
];

#[test]
fn command_tree_has_only_known_declaration_clashes() {
    let (config, registry) = bundled_command_inputs().expect("bundled command inputs");
    let commands = PluginCommandRegistry::build(&config, &registry).expect("plugin commands");
    let clashes = command_tree(&commands)
        .expect("command tree")
        .declaration_clashes();
    assert_eq!(clashes, KNOWN_CLASHES);
}
