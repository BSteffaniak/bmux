//! What the command line asks for, and the configuration and runtime that selects.
use std::path::PathBuf;

use bmux_cli_args::Parser;
use bmux_error::{Context as _, Result, bail};

use crate::runtime_selection::{RuntimeRequest, RuntimeSelection};

bmux_cli_args::args! {
/// Explicit process intent. External roots are attach-only and never fall back.
#[derive(Debug)]
pub struct Arguments {
    /// Attach only to this complete runtime root (config/runtime/data/state).
    pub runtime_root: Option<PathBuf> [.long().conflicts_with_all(["companion", "managed_root"])],
    /// Attach to the standard BMUX runtime NAME, the one `bmux attach` (`bmux --runtime NAME
    /// attach`) uses, at its usual (XDG) paths: `default` is the server you already run.
    /// Attach only; never starts one. Overrides `[bterm.attach].runtime`.
    pub runtime: Option<String> [.long().check(validate_runtime_name).conflicts_with_all(["runtime_root", "companion", "managed_root"])],
    /// Verified BMUX executable accompanied by bterm-bundle.json.
    pub companion: Option<PathBuf> [.long()],
    /// Complete persistent root for the managed companion.
    pub managed_root: Option<PathBuf> [.long()],
    /// Validated sandbox execution descriptor; never an implicit host fallback.
    pub execution_context: Option<PathBuf> [.long().conflicts_with_all(["runtime_root", "managed_root", "companion"])],
    /// Explicit named slot; attach only, never launch or replace its companion.
    pub slot: Option<String> [.long().requires("slots_manifest").conflicts_with_all(["runtime_root", "managed_root", "companion", "execution_context"])],
    /// Explicit absolute slot manifest used only with --slot.
    pub slots_manifest: Option<PathBuf> [.long().requires("slot")],
    /// Bterm configuration overlay (below all selected BMUX sources).
    pub config: Option<PathBuf> [.long()],
    /// BMUX configuration overlay (highest BMUX file priority).
    pub bmux_config: Option<PathBuf> [.long()],
    /// Do not discover the host BMUX configuration family.
    pub no_bmux_config: bool [.long()],
    /// Resolve scoped/project configuration for this target kind. Project files rank
    /// below environment and --config overlays and cannot set the shell, plugins,
    /// network services or theme scripts.
    pub config_scope: Option<String> [.long()],
    /// Select a composition profile using the existing BMUX resolver.
    pub config_profile: Option<String> [.long()],
    pub command: Option<ConfigurationCommand> [subcommand],
    /// Select an active local Linux graphical login when display settings are absent.
    pub desktop_session: Option<String> [.long()],
    /// Reuse local pane zoom preferences in this explicit presentation namespace.
    /// Not server identity or permission. Duplicate names share saved preferences,
    /// not live state. Without this option each window's pane zoom is ephemeral.
    pub view_binding: Option<String> [.long().check(validate_view_binding)],
    /// Show the start screen, even where a launch was told to always do the same.
    pub start_screen: bool [.long().conflicts_with_all(["session", "runtime_root", "runtime", "execution_context", "slot"])],
    /// Existing BMUX attachment target; omission uses BMUX's normal selection.
    pub session: Option<String> [.long()],
}
}

impl Parser for Arguments {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bterm")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Native BMUX window"),
        )
    }
}

fn validate_runtime_name(value: &str) -> std::result::Result<(), bmux_cli_args::Rejection> {
    crate::runtime_paths::validate_runtime_name(value)
        .map_err(|error| bmux_cli_args::Rejection::Reason(error.to_string()))
}

fn validate_view_binding(value: &str) -> std::result::Result<(), bmux_cli_args::Rejection> {
    crate::pane_zoom::PaneViewBinding::new(value, "validation")
        .map(drop)
        .map_err(|error| bmux_cli_args::Rejection::Reason(error.to_string()))
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub enum ConfigurationCommand {
    /// Start or reuse the exact managed companion without opening a window.
    ManagedConnect [.hide(true)],
    /// Read-only configuration inspection; never opens a companion or window.
    Config {
        command: ConfigurationAction [subcommand],
    } [],
    /// Which shaders there are, and what is wrong with one; never opens a window.
    Shaders {
        command: crate::shaders_cli::ShadersCommand [subcommand],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub enum ConfigurationAction {
    /// Explain selected configuration sources, safe settings, and execution paths.
    Explain [],
}
}

impl Arguments {
    /// Capture complete runtime intent once. An external root bypasses bundle
    /// discovery entirely and never reads the user's default BMUX roots.
    pub fn resolve(&self) -> Result<RuntimeSelection> {
        if let Some(root) = &self.runtime_root {
            return RuntimeSelection::resolve(Some(root.clone()), PathBuf::new(), PathBuf::new());
        }
        let companion = self.companion_path()?;
        let root = match &self.managed_root {
            Some(root) => root.clone(),
            None => default_managed_root()?,
        };
        RuntimeSelection::resolve(None, companion, root)
    }

    /// The standard runtime to attach to, named by `--runtime`, else by
    /// `[bterm.attach].runtime`. An explicit root needs none; sandboxes and slots, which select
    /// their own, are looked at first.
    pub(super) fn standard_runtime<'a>(
        &'a self,
        configuration: &'a crate::configuration::ResolvedConfiguration,
    ) -> Option<&'a str> {
        if self.runtime_root.is_some() {
            return None;
        }
        self.runtime
            .as_deref()
            .or(configuration.native.attach.runtime.as_deref())
    }

    fn companion_path(&self) -> Result<PathBuf> {
        match &self.companion {
            Some(path) => Ok(path.clone()),
            None => Ok(std::env::current_exe()
                .context("locate Bterm bundle")?
                .parent()
                .context("Bterm executable has no bundle directory")?
                .join(if cfg!(windows) { "bmux.exe" } else { "bmux" })),
        }
    }
}

impl Arguments {
    /// What another window is started with, which asks what to open: the same configuration,
    /// and nothing that names a session or a server. `None` in a sandbox, which must not
    /// reach outside.
    pub(super) fn another_window(&self) -> Option<Vec<std::ffi::OsString>> {
        if self.execution_context.is_some() {
            return None;
        }
        let mut arguments = vec!["--start-screen".into()];
        for (name, path) in [
            ("--companion", &self.companion),
            ("--managed-root", &self.managed_root),
            ("--config", &self.config),
            ("--bmux-config", &self.bmux_config),
        ] {
            if let Some(path) = path {
                arguments.extend([name.into(), path.into()]);
            }
        }
        for (name, value) in [
            ("--config-scope", &self.config_scope),
            ("--config-profile", &self.config_profile),
            ("--desktop-session", &self.desktop_session),
        ] {
            if let Some(value) = value {
                arguments.extend([name.into(), value.into()]);
            }
        }
        if self.no_bmux_config {
            arguments.push("--no-bmux-config".into());
        }
        Some(arguments)
    }

    pub(super) fn capture_configuration(
        &self,
    ) -> Result<(
        crate::configuration::ResolvedConfiguration,
        Option<bmux_cli::application_execution::ValidatedExecutionContext>,
        Option<bmux_cli::application_execution::ValidatedSlotContext>,
    )> {
        use crate::configuration::{ConfigOptions, SourcePaths, SourcePolicy};
        use bmux_cli::application_execution::{CapturedEnvironment, ConfigurationInheritance};
        let environment = CapturedEnvironment::capture();
        let sandbox = bmux_cli::application_execution::recognize(
            &environment,
            self.execution_context.as_deref(),
        )?;
        let slot = self
            .slot
            .as_ref()
            .map(|name| {
                bmux_cli::application_execution::capture_slot(
                    name,
                    self.slots_manifest
                        .as_deref()
                        .context("slot requires explicit manifest")?,
                    &environment,
                )
            })
            .transpose()?;
        bmux_error::ensure!(
            sandbox.is_none() || slot.is_none(),
            "slot selection conflicts with sandbox execution context"
        );
        if sandbox.is_some() {
            bmux_error::ensure!(
                self.runtime_root.is_none()
                    && self.managed_root.is_none()
                    && self.companion.is_none(),
                "sandbox execution context conflicts with explicit runtime or companion selection"
            );
        }
        let mut options = ConfigOptions {
            policy: if self.no_bmux_config {
                SourcePolicy::BtermOnly
            } else {
                SourcePolicy::Inherit
            },
            bterm: SourcePaths {
                cli: self.config.clone(),
                ..SourcePaths::default()
            },
            bmux: SourcePaths {
                cli: self.bmux_config.clone(),
                ..SourcePaths::default()
            },
            forced_profile: self.config_profile.clone(),
            ..ConfigOptions::default()
        };
        let cwd = std::env::current_dir()?;
        options.scope = self
            .config_scope
            .as_ref()
            .map(|name| bmux_config::ConfigScopeTarget::with_cwd(name.clone(), cwd.clone()));
        let mut inputs = if let Some(context) = &sandbox {
            bmux_error::ensure!(
                self.config.is_none() && self.bmux_config.is_none(),
                "sandbox configuration is selected by its descriptor; overlays require a new sandbox snapshot"
            );
            options.policy = SourcePolicy::Explicit;
            options.bterm.primary = Some(context.root.join("config/bterm/bterm.toml"));
            options.bmux.primary = Some(match &context.configuration {
                ConfigurationInheritance::Clean => context.config_paths.config_file(),
                ConfigurationInheritance::Snapshot { path, .. } => path.clone(),
            });
            let selected_environment = context
                .environment
                .0
                .iter()
                .filter_map(|(key, value)| {
                    key.clone()
                        .into_string()
                        .ok()
                        .map(|key| (key, value.clone()))
                })
                .collect();
            options.capture_selected_with_environment(
                crate::runtime_paths::BtermPaths::from_root(context.root.clone())?,
                cwd,
                selected_environment,
            )?
        } else if let Some(slot) = &slot {
            options.policy = SourcePolicy::Explicit;
            let paths = crate::runtime_paths::BtermPaths {
                config_dir: slot.config_paths.config_dir.clone(),
                cache_dir: slot.config_paths.state_dir.join("cache"),
                data_dir: slot.config_paths.data_dir.clone(),
                state_dir: slot.config_paths.state_dir.clone(),
                log_dir: slot.log_dir.clone(),
            };
            options.bterm.primary = Some(paths.config_file());
            options.bterm.state = Some(paths.state_config_file());
            options.bmux.base = slot.base_config_path.clone();
            options.bmux.primary = Some(slot.config_paths.config_file());
            options.bmux.state = Some(slot.config_paths.state_config_file());
            let selected = environment
                .0
                .iter()
                .filter_map(|(key, value)| {
                    key.clone()
                        .into_string()
                        .ok()
                        .map(|key| (key, value.clone()))
                })
                .collect();
            options.capture_selected_with_environment(paths, cwd, selected)?
        } else {
            let environment = environment
                .0
                .into_iter()
                .filter_map(|(key, value)| key.into_string().ok().map(|key| (key, value)))
                .collect();
            options.capture_with_environment(cwd, environment, self.managed_root.as_deref())?
        };
        if let Some(context) = &sandbox
            && let Some(frozen) = &context.bterm_configuration
        {
            inputs.bterm = frozen.clone();
        }
        Ok((inputs.resolve()?, sandbox, slot))
    }
}

fn default_managed_root() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .context("set --managed-root or LOCALAPPDATA")?
    } else if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(path)
    } else {
        PathBuf::from(std::env::var_os("HOME").context("set --managed-root or HOME")?)
            .join(".local/state")
    };
    if !base.is_absolute() {
        bail!("managed state base must be absolute; set --managed-root");
    }
    Ok(base.join("bterm/bmux"))
}

/// Which runtime the arguments select. A managed one is only named here: verifying its bundle
/// reads every file of it.
pub(super) fn request_runtime(
    arguments: &Arguments,
    configuration: &crate::configuration::ResolvedConfiguration,
    sandbox: Option<&bmux_cli::application_execution::ValidatedExecutionContext>,
    slot: Option<&bmux_cli::application_execution::ValidatedSlotContext>,
) -> Result<RuntimeRequest> {
    let selection = if let Some(context) = &sandbox {
        RuntimeSelection::External {
            roots: sandbox_roots(context),
        }
    } else if let Some(slot) = &slot {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots {
                config_dir: slot.config_paths.config_dir.clone(),
                runtime_dir: slot.config_paths.runtime_dir.clone(),
                data_dir: slot.config_paths.data_dir.clone(),
                state_dir: slot.config_paths.state_dir.clone(),
            },
        }
    } else if let Some(root) = &arguments.runtime_root {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots::from_root(root.clone())?,
        }
    } else if let Some(name) = arguments.standard_runtime(configuration) {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots::standard(name)?,
        }
    } else {
        return Ok(RuntimeRequest::Managed {
            companion: arguments.companion_path()?,
            roots: configuration.inputs.paths.managed_roots()?,
        });
    };
    Ok(RuntimeRequest::Selected(selection))
}

fn sandbox_roots(
    context: &bmux_cli::application_execution::ValidatedExecutionContext,
) -> crate::runtime_paths::RuntimeRoots {
    let paths = &context.config_paths;
    crate::runtime_paths::RuntimeRoots {
        config_dir: paths.config_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        data_dir: paths.data_dir.clone(),
        state_dir: paths.state_dir.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_selection_conflicts_with_launch_authority() {
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime-root", "/a", "--companion", "/bmux"])
                .is_err()
        );
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime-root", "/a", "--managed-root", "/b"])
                .is_err()
        );
        assert!(Arguments::try_parse_from(["bterm", "--runtime-root", "/a"]).is_ok());
    }

    #[test]
    fn another_window_keeps_the_configuration_and_asks_what_to_open() {
        let of = |arguments: &[&str]| {
            let all = std::iter::once("bterm").chain(arguments.iter().copied());
            Arguments::try_parse_from(all).unwrap().another_window()
        };
        let kept = ["--managed-root", "/m", "--config", "/c", "--no-bmux-config"];
        let mut asked = vec!["--session", "work"];
        asked.extend(kept);
        let another = of(&asked).unwrap();
        assert_eq!(another[0], "--start-screen");
        assert_eq!(another[1..], kept);
        let parsed = Arguments::try_parse_from(std::iter::once("bterm".into()).chain(another));
        assert!(parsed.unwrap().start_screen);
        assert_eq!(of(&["--runtime", "default"]).unwrap(), ["--start-screen"]);
        assert_eq!(of(&["--execution-context", "/sandbox.json"]), None);
    }

    /// `--runtime NAME` names a standard runtime, never a path, and excludes explicit roots.
    #[test]
    fn standard_runtime_selection_takes_a_name() {
        assert!(Arguments::try_parse_from(["bterm", "--runtime", "default"]).is_ok());
        assert!(Arguments::try_parse_from(["bterm", "--runtime", "../x"]).is_err());
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime", "default", "--runtime-root", "/a"])
                .is_err()
        );
        let roots = crate::runtime_paths::RuntimeRoots::standard("work").unwrap();
        assert!(roots.runtime_dir.ends_with("runtimes/work"));
    }

    #[test]
    fn explicit_view_binding_is_optional_and_not_an_attachment_target() {
        let default = Arguments::try_parse_from(["bterm"]).unwrap();
        assert!(default.view_binding.is_none());
        let named = Arguments::try_parse_from([
            "bterm",
            "--view-binding",
            "work-left",
            "--session",
            "actual-session",
        ])
        .unwrap();
        assert_eq!(named.view_binding.as_deref(), Some("work-left"));
        assert_eq!(named.session.as_deref(), Some("actual-session"));
        assert!(Arguments::try_parse_from(["bterm", "--view-binding", ""]).is_err());
        assert!(Arguments::try_parse_from(["bterm", "--view-binding", "bad\nlabel"]).is_err());
    }
}
