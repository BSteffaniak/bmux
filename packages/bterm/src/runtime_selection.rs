//! Exact managed target routing. Selection never starts, stops, or repairs a runtime.

use std::path::PathBuf;

use bmux_error::{Result, ensure};
use serde::{Deserialize, Serialize};
use switchy_digest::Sha256;

use crate::compatibility::VerifiedCompanion;
use crate::configuration::{ResolvedConfiguration, source_name};
use crate::runtime_paths::RuntimeRoots;

/// Complete expected identity, suitable for comparison with an authenticated live
/// identity. A filesystem record alone is never readiness or ownership proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedTargetIdentity {
    pub schema_version: u32,
    pub compatibility_id: String,
    pub artifact_set_sha256: String,
    pub companion_sha256: String,
    pub configuration_id: String,
    pub scope_id: String,
    /// Explicit installation roots captured BEFORE target-owned path derivation.
    /// Data remains here across artifact changes. Storage admission is separate.
    pub durable_roots: RuntimeRoots,
}

impl ManagedTargetIdentity {
    /// Full digest, never a display/build label or an executable path hash.
    pub fn target_id(&self) -> Result<String> {
        digest(b"bterm-managed-target-v1", &serde_json::to_vec(self)?)
    }

    /// Exact comparison is mandatory even when socket/registry names match.
    /// The caller must obtain `observed` from the live identity handshake.
    pub fn verify_identity(&self, observed: &Self) -> Result<()> {
        ensure!(
            self == observed,
            "managed companion target identity mismatch"
        );
        Ok(())
    }
}

/// There is deliberately no fallback from an external runtime to a managed one.
#[derive(Debug, Clone)]
pub enum RuntimeSelection {
    Managed {
        roots: RuntimeRoots,
        companion: VerifiedCompanion,
        identity: Box<ManagedTargetIdentity>,
    },
    /// Attach only. Failure never grants launch/replace authority.
    External { roots: RuntimeRoots },
}

/// The runtime a window was asked for, before a managed one's bundle is read.
#[derive(Debug, Clone)]
pub enum RuntimeRequest {
    /// This bundle's own companion.
    Managed {
        companion: PathBuf,
        roots: RuntimeRoots,
    },
    Selected(RuntimeSelection),
}

impl RuntimeRequest {
    #[must_use]
    pub const fn is_managed(&self) -> bool {
        matches!(
            self,
            Self::Managed { .. } | Self::Selected(RuntimeSelection::Managed { .. })
        )
    }

    /// Where the runtime keeps its data, also what is installed there.
    #[must_use]
    pub fn data_dir(&self) -> &std::path::Path {
        match self {
            Self::Managed { roots, .. } => &roots.data_dir,
            Self::Selected(selection) => &selection.roots().data_dir,
        }
    }

    /// The selection, verifying a managed companion's whole bundle.
    ///
    /// # Errors
    /// The bundle is incomplete, changed or not this frontend's.
    pub fn resolve(self, configuration: &ResolvedConfiguration) -> Result<RuntimeSelection> {
        match self {
            Self::Managed { companion, roots } => {
                RuntimeSelection::resolve_configured(None, companion, roots, configuration)
            }
            Self::Selected(selection) => Ok(selection),
        }
    }

    /// Whose preferences this runtime's windows share: known without reading the bundle, and
    /// the same for every build of it.
    ///
    /// # Errors
    /// The managed roots are not usable paths.
    pub fn preference_target(&self, configuration: &ResolvedConfiguration) -> Result<String> {
        let managed = |state_dir: &std::path::Path, scope_id: &str| {
            format!("managed:{}:{scope_id}", state_dir.display())
        };
        Ok(match self {
            Self::Managed { roots, .. } => {
                let durable = roots.normalized()?;
                let scope = scope_id(&durable, &configured_scope(configuration)?)?;
                managed(&durable.state_dir, &scope)
            }
            Self::Selected(RuntimeSelection::Managed { identity, .. }) => {
                managed(&identity.durable_roots.state_dir, &identity.scope_id)
            }
            Self::Selected(RuntimeSelection::External { roots }) => {
                format!("external:{}", roots.runtime_dir.display())
            }
        })
    }
}

impl RuntimeRequest {
    /// The installation a managed runtime keeps its layouts in, and which of them belong to the
    /// same configuration sources; `None` for a runtime that was named.
    ///
    /// # Errors
    /// The managed roots are not usable paths.
    pub fn installation(
        &self,
        configuration: &ResolvedConfiguration,
    ) -> Result<Option<(RuntimeRoots, String)>> {
        let Self::Managed { roots, .. } = self else {
            return Ok(None);
        };
        let durable = roots.normalized()?;
        let scope = scope_id(&durable, &configured_scope(configuration)?)?;
        Ok(Some((durable, scope)))
    }

    /// Which build's companion this would start; `None` for a runtime that was named, or a bundle
    /// that cannot be read.
    pub(crate) fn build(&self) -> Option<String> {
        let Self::Managed { companion, .. } = self else {
            return None;
        };
        crate::compatibility::build_of(companion).ok()
    }
}

/// What tells apart the runtimes of differently selected configurations.
fn configured_scope(configuration: &ResolvedConfiguration) -> Result<Vec<u8>> {
    let scope = configuration.inputs.options.scope.as_ref();
    Ok(serde_json::to_vec(&(
        configuration.inputs.options.forced_profile.as_ref(),
        scope.map(|scope| (&scope.name, &scope.attributes)),
        configuration
            .sources
            .iter()
            .map(|source| {
                let origin = source.inline_origin.as_deref();
                (&source.family, source_name(&source.path, origin))
            })
            .collect::<Vec<_>>(),
    ))?)
}

fn scope_id(durable_roots: &RuntimeRoots, scope: &[u8]) -> Result<String> {
    digest(
        b"bterm-runtime-scope-v1",
        &serde_json::to_vec(&(durable_roots, scope))?,
    )
}

impl RuntimeSelection {
    /// Legacy caller with no captured configuration. Uses the same deterministic
    /// target machinery with a distinct unconfigured identity; never claims it
    /// is equivalent to a configured launch.
    pub fn resolve(
        runtime_root: Option<PathBuf>,
        companion: PathBuf,
        managed_root: PathBuf,
    ) -> Result<Self> {
        if let Some(root) = runtime_root {
            return Ok(Self::External {
                roots: RuntimeRoots::from_root(root)?,
            });
        }
        Self::resolve_captured(None, companion, RuntimeRoots::from_root(managed_root)?)
    }

    pub fn resolve_captured(
        runtime_root: Option<PathBuf>,
        companion: PathBuf,
        managed_roots: RuntimeRoots,
    ) -> Result<Self> {
        if let Some(root) = runtime_root {
            return Ok(Self::External {
                roots: RuntimeRoots::from_root(root)?,
            });
        }
        Self::managed(
            companion,
            managed_roots,
            "unconfigured-v1".to_owned(),
            b"unconfigured-v1",
        )
    }

    /// Shared by native launch and config inspection. Uses only captured inputs;
    /// no environment discovery, directory creation, or companion startup occurs.
    /// External roots bypass bundle inspection and retain their exact layout.
    pub fn resolve_configured(
        runtime_root: Option<PathBuf>,
        companion: PathBuf,
        managed_roots: RuntimeRoots,
        configuration: &ResolvedConfiguration,
    ) -> Result<Self> {
        if let Some(root) = runtime_root {
            return Ok(Self::External {
                roots: RuntimeRoots::from_root(root)?,
            });
        }
        let scope = configured_scope(configuration)?;
        Self::managed(
            companion,
            managed_roots,
            configuration.runtime_configuration_id.clone(),
            &scope,
        )
    }

    fn managed(
        executable: PathBuf,
        roots: RuntimeRoots,
        configuration_id: String,
        scope: &[u8],
    ) -> Result<Self> {
        let companion = VerifiedCompanion::load(executable)?;
        let durable_roots = roots.normalized()?;
        let scope_id = scope_id(&durable_roots, scope)?;
        let identity = ManagedTargetIdentity {
            schema_version: 1,
            compatibility_id: companion.bundle_id.clone(),
            artifact_set_sha256: companion.artifact_set_sha256.clone(),
            companion_sha256: companion.sha256.clone(),
            configuration_id,
            scope_id,
            durable_roots,
        };
        let roots = identity.durable_roots.for_target(&identity.target_id()?)?;
        Ok(Self::Managed {
            roots,
            companion,
            identity: Box::new(identity),
        })
    }

    #[must_use]
    pub fn managed_identity(&self) -> Option<&ManagedTargetIdentity> {
        match self {
            Self::Managed { identity, .. } => Some(identity.as_ref()),
            Self::External { .. } => None,
        }
    }

    #[must_use]
    pub const fn roots(&self) -> &RuntimeRoots {
        match self {
            Self::Managed { roots, .. } | Self::External { roots } => roots,
        }
    }
}

fn digest(domain: &[u8], bytes: &[u8]) -> Result<String> {
    use std::fmt::Write as _;
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update([0]);
    digest.update(bytes);
    let mut result = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(result, "{byte:02x}")?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ManagedTargetIdentity {
        ManagedTargetIdentity {
            schema_version: 1,
            compatibility_id: "bterm-bmux-v1".to_owned(),
            artifact_set_sha256: "a".repeat(64),
            companion_sha256: "b".repeat(64),
            configuration_id: "c".repeat(64),
            scope_id: "d".repeat(64),
            durable_roots: RuntimeRoots::from_root(crate::runtime_paths::rooted(
                "/explicit-installation",
            ))
            .unwrap(),
        }
    }

    /// The configuration that `bterm` started in `cwd` has, with settings given as text.
    fn started_in(cwd: &str, inline: Option<&str>) -> ResolvedConfiguration {
        let root = std::env::temp_dir().join("bterm-scope-unit");
        let mut options = crate::configuration::ConfigOptions::default();
        options.bterm.primary = Some(root.join("bterm.toml"));
        options.bterm.inline = inline.map(str::to_owned);
        options
            .capture_selected(
                crate::runtime_paths::BtermPaths::from_root(root.clone()).unwrap(),
                root.join(cwd),
            )
            .unwrap()
            .resolve()
            .unwrap()
    }

    #[test]
    fn where_bterm_is_started_does_not_choose_another_server() {
        let inline = Some("[bterm.start]\non_launch = \"continue\"\n");
        let (here, there) = (started_in("here", inline), started_in("there", inline));
        assert_eq!(
            configured_scope(&here).unwrap(),
            configured_scope(&there).unwrap()
        );
        let zoom = |configuration| {
            crate::zoom_preferences::PreferenceStore::for_configuration(configuration, "managed")
                .unwrap()
                .key()
                .to_owned()
        };
        assert_eq!(zoom(&here), zoom(&there));
        // Settings given as text are still a source of their own.
        assert_ne!(
            configured_scope(&here).unwrap(),
            configured_scope(&started_in("here", None)).unwrap()
        );
    }

    /// Files are told apart by their path, as ever: another name here loses saved sessions.
    #[test]
    fn a_file_is_named_by_its_path() {
        let configuration = started_in("here", None);
        let paths: Vec<_> = configuration
            .sources
            .iter()
            .map(|source| (source.family.clone(), source.path.clone()))
            .collect();
        assert!(!paths.is_empty());
        assert_eq!(
            configured_scope(&configuration).unwrap(),
            serde_json::to_vec(&(None::<&str>, None::<&str>, paths)).unwrap()
        );
    }

    #[test]
    fn external_never_loads_or_falls_back_to_companion() {
        let root = std::env::temp_dir().join("bterm-external-unit");
        let selection = RuntimeSelection::resolve(
            Some(root.clone()),
            PathBuf::from("invalid-companion"),
            PathBuf::from("invalid-managed-root"),
        )
        .unwrap();
        assert!(selection.managed_identity().is_none());
        assert_eq!(selection.roots().runtime_dir, root.join("runtime"));
    }

    #[test]
    fn invalid_external_root_is_error_not_managed_fallback() {
        assert!(
            RuntimeSelection::resolve(
                Some(PathBuf::from("relative")),
                PathBuf::from("companion"),
                std::env::temp_dir()
            )
            .is_err()
        );
    }

    #[test]
    fn every_identity_dimension_is_verified_not_just_a_short_socket_name() {
        let expected = identity();
        let baseline = expected.target_id().unwrap();
        assert_eq!(baseline, expected.target_id().unwrap());
        assert_eq!(baseline.len(), 64);
        for field in 0..6 {
            let mut changed = expected.clone();
            match field {
                0 => changed.compatibility_id.push('x'),
                1 => changed.artifact_set_sha256 = "e".repeat(64),
                2 => changed.companion_sha256 = "e".repeat(64),
                3 => changed.configuration_id = "e".repeat(64),
                4 => changed.scope_id = "e".repeat(64),
                _ => changed.durable_roots.data_dir.push("other"),
            }
            assert_ne!(baseline, changed.target_id().unwrap());
            assert!(expected.verify_identity(&changed).is_err());
        }
        expected.verify_identity(&expected).unwrap();
    }

    #[test]
    fn artifacts_coexist_without_selecting_empty_installation() {
        let old = identity();
        let mut new = old.clone();
        new.companion_sha256 = "e".repeat(64);
        let first = old
            .durable_roots
            .for_target(&old.target_id().unwrap())
            .unwrap();
        let second = new
            .durable_roots
            .for_target(&new.target_id().unwrap())
            .unwrap();
        assert_ne!(first.runtime_dir, second.runtime_dir);
        assert_eq!(first.state_dir, second.state_dir);
        assert_eq!(first.state_dir, old.durable_roots.state_dir);
        assert_ne!(first.config_dir, second.config_dir);
        assert_eq!(first.data_dir, second.data_dir);
        assert_eq!(first.data_dir, old.durable_roots.data_dir);
    }
}
