# bmux_cli_args

Command-line declaration, parsing, help and error text for bmux.

Commands are a tree of `Command` values with `Arg` declarations. Static
commands are declared once with the `args!`, `subcommands!` and `value_enum!`
macros, which also decode the parsed values into typed structs and enums;
plugins add commands to the same tree at runtime from their manifests.
