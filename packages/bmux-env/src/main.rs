//! `bmux-env` binary — thin wrapper around [`bmux_env`] lib.
//!
//! See [`bmux_env`] for the full command surface. This binary is identical
//! to the `bmux env` / `bmux slot` subcommand trees exposed by bmux_cli.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

use std::path::PathBuf;
use std::process::ExitCode;

use bmux_cli_args::Parser;
use bmux_env::{
    InstallMode, InstallOutcome, InstallParams, PrintFormat, ShellKind, SlotOutputFormat,
    UninstallOutcome, cmd_exec, cmd_install, cmd_print, cmd_shell, cmd_slot_doctor, cmd_slot_list,
    cmd_slot_paths, cmd_slot_show, cmd_uninstall,
};

bmux_cli_args::args! {
#[derive(Debug)]
struct Cli {
    command: Command [subcommand],
}
}

impl Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux-env")
                .version(env!("CARGO_PKG_VERSION"))
                .about(env!("CARGO_PKG_DESCRIPTION")),
        )
    }
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
enum Command {
    /// Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`.
    Shell {
        shell: ShellKindArg [.long().default_value("auto")],
    } [],
    /// Run a command with a slot's env applied (re-execs via execvp).
    Exec {
        slot: String [],
        argv: Vec<String> [.trailing_var_arg(true).required(true)],
    } [],
    /// Print the resolved env-var set as structured data.
    Print {
        format: PrintFormatArg [.long().default_value("shell")],
    } [],
    /// List all declared slots.
    List {
        format: SlotOutputFormatArg [.long().default_value("toml")],
    } [],
    /// Show a single slot's detail.
    Show {
        name: Option<String> [],
        format: SlotOutputFormatArg [.long().default_value("toml")],
    } [],
    /// Print a slot's resolved paths.
    Paths { name: Option<String> [] } [],
    /// Validate the slot manifest.
    Doctor [],
    /// Install a new slot (writes to the manifest unless it is read-only).
    Install {
        /// New slot name.
        name: String [],
        /// Path to the source `bmux` binary.
        binary: PathBuf [],
        /// Disable base-config inheritance for this slot.
        no_inherit_base: bool [.long()],
        /// Symlink the binary (default) or copy it.
        mode: InstallModeArg [.long().default_value("symlink")],
        /// Destination bin dir for `bmux-<slot>`. Defaults to ~/.local/bin.
        bin_dir: Option<PathBuf> [.long()],
        /// Output format for the printed block.
        format: SlotOutputFormatArg [.long().default_value("toml")],
        /// Do not modify disk; just print what would happen.
        dry_run: bool [.long()],
        /// Replace an existing slot with the same name.
        overwrite: bool [.long()],
        /// Skip interactive confirmation prompts. Requires `--overwrite`
        /// when a slot with the same name already exists.
        yes: bool [.long().short_named('y')],
    } [],
    /// Uninstall a slot.
    Uninstall {
        name: String [],
        /// Also remove the slot's config/data/state/log dirs.
        purge: bool [.long()],
        /// Destination bin dir the slot binary lives in.
        bin_dir: Option<PathBuf> [.long()],
    } [],
}
}

bmux_cli_args::value_enum! {
#[derive(Copy, Clone, Debug)]
enum ShellKindArg {
    Auto,
    Bash,
    Zsh,
    Fish,
    Nushell,
    Powershell,
    Posix,
}
}

impl From<ShellKindArg> for ShellKind {
    fn from(v: ShellKindArg) -> Self {
        match v {
            ShellKindArg::Auto => Self::Auto,
            ShellKindArg::Bash => Self::Bash,
            ShellKindArg::Zsh => Self::Zsh,
            ShellKindArg::Fish => Self::Fish,
            ShellKindArg::Nushell => Self::Nushell,
            ShellKindArg::Powershell => Self::Powershell,
            ShellKindArg::Posix => Self::Posix,
        }
    }
}

bmux_cli_args::value_enum! {
#[derive(Copy, Clone, Debug)]
enum PrintFormatArg {
    Shell,
    Json,
    Nix,
    Fish,
}
}

impl From<PrintFormatArg> for PrintFormat {
    fn from(v: PrintFormatArg) -> Self {
        match v {
            PrintFormatArg::Shell => Self::Shell,
            PrintFormatArg::Json => Self::Json,
            PrintFormatArg::Nix => Self::Nix,
            PrintFormatArg::Fish => Self::Fish,
        }
    }
}

bmux_cli_args::value_enum! {
#[derive(Copy, Clone, Debug)]
enum SlotOutputFormatArg {
    Toml,
    Json,
    Nix,
}
}

impl From<SlotOutputFormatArg> for SlotOutputFormat {
    fn from(v: SlotOutputFormatArg) -> Self {
        match v {
            SlotOutputFormatArg::Toml => Self::Toml,
            SlotOutputFormatArg::Json => Self::Json,
            SlotOutputFormatArg::Nix => Self::Nix,
        }
    }
}

bmux_cli_args::value_enum! {
#[derive(Copy, Clone, Debug)]
enum InstallModeArg {
    Symlink,
    Copy,
}
}

impl From<InstallModeArg> for InstallMode {
    fn from(v: InstallModeArg) -> Self {
        match v {
            InstallModeArg::Symlink => Self::Symlink,
            InstallModeArg::Copy => Self::Copy,
        }
    }
}

#[cfg(test)]
mod cli_pin_tests;

/// Parses a command line as `run` does; otherwise gives the exit code and
/// the text printed instead of running.
#[cfg(test)]
fn parse_outcome<'a>(argv: impl Iterator<Item = &'a str>) -> Result<Cli, (u8, String)> {
    Cli::try_parse_from(argv).map_err(|error| (error.exit_code(), error.to_string()))
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("bmux-env: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run() -> bmux_error::Result<u8> {
    let cli = Cli::parse();
    let mut stdout = std::io::stdout().lock();
    match cli.command {
        Command::Shell { shell } => {
            cmd_shell(&mut stdout, shell.into())?;
            Ok(0)
        }
        Command::Exec { slot, argv } => {
            cmd_exec(&slot, &argv)?;
            Ok(0)
        }
        Command::Print { format } => {
            cmd_print(&mut stdout, format.into())?;
            Ok(0)
        }
        Command::List { format } => {
            cmd_slot_list(&mut stdout, format.into())?;
            Ok(0)
        }
        Command::Show { name, format } => {
            cmd_slot_show(&mut stdout, name.as_deref(), None, format.into())?;
            Ok(0)
        }
        Command::Paths { name } => {
            cmd_slot_paths(&mut stdout, name.as_deref(), None)?;
            Ok(0)
        }
        Command::Doctor => {
            let ok = cmd_slot_doctor(&mut stdout)?;
            Ok(if ok { 0 } else { 1 })
        }
        Command::Install {
            name,
            binary,
            no_inherit_base,
            mode,
            bin_dir,
            format,
            dry_run,
            overwrite,
            yes,
        } => {
            let params = InstallParams {
                name,
                binary,
                inherit_base: !no_inherit_base,
                mode: mode.into(),
                bin_dir,
                format: format.into(),
                dry_run,
                overwrite,
                yes,
            };
            match cmd_install(&mut stdout, &params)? {
                InstallOutcome::Written | InstallOutcome::DryRun => Ok(0),
                // Distinct exit code for Nix-style declarative refusal so
                // automation can detect it cleanly.
                InstallOutcome::RefusedReadOnly => Ok(77),
                InstallOutcome::RefusedDuplicate | InstallOutcome::RefusedCancelled => Ok(1),
            }
        }
        Command::Uninstall {
            name,
            purge,
            bin_dir,
        } => match cmd_uninstall(&mut stdout, &name, purge, bin_dir.as_deref())? {
            UninstallOutcome::Removed => Ok(0),
            UninstallOutcome::RefusedReadOnly => Ok(77),
        },
    }
}
