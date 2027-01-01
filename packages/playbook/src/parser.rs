//! Shared playbook file parsing and include resolution.
use super::types::{Playbook, Step};
use super::{parse_dsl, parse_toml, types};
use bmux_error::{Context, Result, bail};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use switchy_fs::sync::{self as fs, Dir, File, OpenOptions};

/// Maximum include depth to prevent circular includes.
const MAX_INCLUDE_DEPTH: usize = 10;

/// Parse a playbook from a file path. Detects format by extension.
/// Resolves `@include` / `include = [...]` directives recursively.
/// # Errors
///
/// Returns an error if the file cannot be read or parsed.
pub fn parse_file(path: &Path) -> Result<Playbook> {
    let allowed = switchy_env::var_os("BMUX_PLAYBOOK_ALLOWED_ROOT").map(PathBuf::from);
    parse_file_scoped(path, allowed.as_deref())
}

/// Parse with an explicit include boundary. No environment mutation is needed
/// in a multi-owner plugin host.
/// # Errors
/// Returns an error for unreadable inputs or includes escaping the boundary.
pub fn parse_file_scoped(path: &Path, allowed_root: Option<&Path>) -> Result<Playbook> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut seen = BTreeSet::new();
    seen.insert(canonical.clone());
    parse_file_recursive(&canonical, &mut seen, 0, allowed_root)
}

/// Parse a playbook from stdin. Includes are resolved relative to CWD.
/// # Errors
///
/// Returns an error if stdin cannot be read or parsed.
pub fn parse_stdin() -> Result<Playbook> {
    let mut content = String::new();
    switchy_process::stdin()
        .read_to_string(&mut content)
        .context("failed reading stdin")?;

    let (mut playbook, includes) = parse_content(&content)?;

    // Resolve includes relative to CWD
    let base_dir = switchy_env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_resources(&mut playbook.config, &base_dir, None)?;
    let mut seen = BTreeSet::new();
    resolve_includes(&mut playbook, &includes, &base_dir, &mut seen, 0, None)?;
    playbook.config.validate_application_inputs()?;

    Ok(playbook)
}

// ── Include resolution ───────────────────────────────────────────────────────

fn parse_file_recursive(
    path: &Path,
    seen: &mut BTreeSet<PathBuf>,
    depth: usize,
    allowed_root: Option<&Path>,
) -> Result<Playbook> {
    if depth > MAX_INCLUDE_DEPTH {
        bail!("include depth exceeds maximum ({MAX_INCLUDE_DEPTH})");
    }

    if let Some(root) = allowed_root {
        let allowed = fs::canonicalize(root).context("invalid managed allowed root")?;
        let canonical = fs::canonicalize(path).context("managed playbook path must exist")?;
        if !canonical.starts_with(allowed) {
            bail!(
                "managed playbook/include escapes allowed root: {}",
                canonical.display()
            );
        }
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("failed reading {}", path.display()))?;

    let (mut playbook, includes) =
        parse_content(&content).with_context(|| format!("failed parsing {}", path.display()))?;

    let base_dir = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    resolve_resources(&mut playbook.config, &base_dir, allowed_root)?;
    resolve_includes(
        &mut playbook,
        &includes,
        &base_dir,
        seen,
        depth,
        allowed_root,
    )?;

    playbook.config.validate_application_inputs()?;
    Ok(playbook)
}

fn resource_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        bail!("resource path must be relative without traversal");
    }
    Ok(())
}

fn resolve_resources(
    config: &mut types::PlaybookConfig,
    base: &Path,
    allowed: Option<&Path>,
) -> Result<()> {
    for path in config.resources.values_mut() {
        resource_relative(path)?;
        let resolved =
            fs::canonicalize(base.join(&*path)).context("application resource not found")?;
        if let Some(allowed) = allowed {
            bmux_error::ensure!(
                resolved.starts_with(fs::canonicalize(allowed)?),
                "resource escapes allowed root"
            );
        }
        bmux_error::ensure!(
            fs::metadata(&resolved)?.is_file(),
            "resource must be a regular file"
        );
        *path = resolved;
    }
    Ok(())
}

#[allow(clippy::similar_names)]
fn resolve_includes(
    playbook: &mut Playbook,
    includes: &[(usize, String)],
    base_dir: &Path,
    seen: &mut BTreeSet<PathBuf>,
    depth: usize,
    allowed_root: Option<&Path>,
) -> Result<()> {
    if includes.is_empty() {
        return Ok(());
    }

    // Resolve all includes and collect their steps with insertion positions.
    let mut insertions: Vec<(usize, Vec<Step>)> = Vec::new();

    for (insert_at, include_path) in includes {
        let resolved = base_dir.join(include_path);
        let canonical = fs::canonicalize(&resolved)
            .with_context(|| format!("include path not found: {}", resolved.display()))?;

        if !seen.insert(canonical.clone()) {
            bail!(
                "circular include detected: {} already included",
                canonical.display()
            );
        }

        let included = parse_file_recursive(&canonical, seen, depth + 1, allowed_root)
            .with_context(|| format!("failed parsing included file {}", canonical.display()))?;

        // Merge config from included files: parent values take priority,
        // included values fill gaps.  This lets shared setup files provide
        // defaults (e.g. @shell, @env, @var, plugin config) that the
        // including playbook can override.
        merge_included_config(&mut playbook.config, &included.config);

        insertions.push((*insert_at, included.steps));
    }

    // Insert included steps at their declared positions (in reverse order
    // to preserve indices as we insert).
    insertions.sort_by_key(|insertion| std::cmp::Reverse(insertion.0)); // reverse sort by position
    for (insert_at, steps) in insertions {
        let pos = insert_at.min(playbook.steps.len());
        for (i, step) in steps.into_iter().enumerate() {
            playbook.steps.insert(pos + i, step);
        }
    }

    // Re-index all steps sequentially.
    for (i, step) in playbook.steps.iter_mut().enumerate() {
        step.index = i;
    }

    Ok(())
}

/// Merge config from an included playbook into the parent.
///
/// Parent values always take priority.  Included values fill gaps so that
/// shared setup files can provide defaults (e.g. `@shell sh`, `@env`,
/// `@var`, plugin enable/disable) without overriding the includer's config.
///
/// Fields that are **not** merged (they remain parent-only):
/// `name`, `description`, `viewport`, `timeout`, `record`, `verbose`,
/// `render_trace`, `binary`, `bundled_plugin_ids`.
fn merge_included_config(parent: &mut types::PlaybookConfig, included: &types::PlaybookConfig) {
    // shell: fill if parent hasn't set one (first include wins).
    if parent.shell.is_none() && included.shell.is_some() {
        parent.shell.clone_from(&included.shell);
    }

    if parent.input_profile.is_none() {
        parent.input_profile = included.input_profile;
    }

    // env_mode: fill if parent hasn't set one.
    if parent.env_mode.is_none() && included.env_mode.is_some() {
        parent.env_mode = included.env_mode;
    }

    // env: insert included entries that don't already exist in parent.
    for (key, value) in &included.env {
        parent
            .env
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }

    parent.env_from.extend(included.env_from.iter().cloned());
    for (name, path) in &included.resources {
        parent
            .resources
            .entry(name.clone())
            .or_insert_with(|| path.clone());
    }
    // vars: insert included entries that don't already exist in parent.
    for (key, value) in &included.vars {
        parent
            .vars
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }

    // plugins.enable: append included entries that aren't already present.
    for id in &included.plugins.enable {
        if !parent.plugins.enable.contains(id) {
            parent.plugins.enable.push(id.clone());
        }
    }

    // plugins.disable: append included entries that aren't already present.
    for id in &included.plugins.disable {
        if !parent.plugins.disable.contains(id) {
            parent.plugins.disable.push(id.clone());
        }
    }
}

/// Parse raw content, trying TOML first then DSL.
fn parse_content(content: &str) -> Result<(Playbook, Vec<(usize, String)>)> {
    // Try TOML first
    if let Ok(result) = parse_toml::parse_toml(content) {
        return Ok(result);
    }
    // Fall back to DSL
    parse_dsl::parse_dsl(content)
}

/// Copy the parsed include closure into an owner-private source snapshot.
/// File handles are resolved beneath an opened root with no symlink traversal;
/// parsing and copying consume the same bounded bytes, not a later reopen.
/// # Errors
/// Rejects escapes, symlinks, unsupported platforms and oversized source graphs.
pub fn freeze_sources(source: &Path, allowed: &Path, destination: &Path) -> Result<PathBuf> {
    let closure = read_source_closure(source, allowed)?;
    write_source_closure(&closure, destination)
}

/// Identity of the complete bounded include closure for executable-input approval.
/// Uses the same no-follow reads, names and bytes as managed source freezing.
/// # Errors
/// Rejects unreadable, oversized, escaping or symlink-containing source graphs.
pub fn source_closure_sha256(source: &Path, allowed: &Path) -> Result<String> {
    Ok(closure_sha256(&read_source_closure(source, allowed)?))
}

/// Freeze only the exact closure approved by the caller. Hash verification and
/// copying consume the same in-memory bytes; no source is reopened after checking.
/// # Errors
/// Rejects changed source closures and all invalid source graphs.
pub fn freeze_sources_verified(
    source: &Path,
    allowed: &Path,
    destination: &Path,
    expected_sha256: &str,
) -> Result<PathBuf> {
    let closure = read_source_closure(source, allowed)?;
    if closure_sha256(&closure) != expected_sha256 {
        bail!("playbook include closure changed since approval");
    }
    write_source_closure(&closure, destination)
}

struct SourceClosure {
    entry: PathBuf,
    files: std::collections::BTreeMap<PathBuf, Vec<u8>>,
    resources: BTreeSet<PathBuf>,
}

fn read_source_closure(source: &Path, allowed: &Path) -> Result<SourceClosure> {
    let relative = normalize_relative(
        source
            .strip_prefix(allowed)
            .context("source escapes allowed root")?,
    )?;
    let root = Dir::open(fs::canonicalize(allowed)?)?;
    let mut closure = SourceClosure {
        entry: relative.clone(),
        files: std::collections::BTreeMap::new(),
        resources: BTreeSet::new(),
    };
    let mut budget = 4 * 1024 * 1024;
    read_source_one(&root, &relative, &mut closure, &mut budget, 0)?;
    Ok(closure)
}

fn closure_sha256(closure: &SourceClosure) -> String {
    let mut hash = switchy_digest::Sha256::new();
    hash.update(b"bmux-playbook-closure-v1\0");
    let entry = closure.entry.as_os_str().as_encoded_bytes();
    hash.update((entry.len() as u64).to_le_bytes());
    hash.update(entry);
    for (name, bytes) in &closure.files {
        let name = name.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    switchy_digest::hex(&hash.finalize())
}

fn write_source_closure(closure: &SourceClosure, destination: &Path) -> Result<PathBuf> {
    fs::create_dir(destination)?;
    for (relative, bytes) in &closure.files {
        let target = destination.join(relative);
        fs::create_dir_all(target.parent().context("source parent missing")?)?;
        fs::write(target, bytes)?;
    }
    Ok(switchy_fs::join(destination, &closure.entry))
}

fn read_source_one(
    root: &Dir,
    relative: &Path,
    closure: &mut SourceClosure,
    budget: &mut usize,
    depth: usize,
) -> Result<()> {
    if depth > MAX_INCLUDE_DEPTH || closure.files.len() >= 128 {
        bail!("managed source closure exceeds depth/file limit");
    }
    let relative = normalize_relative(relative)?;
    if closure.files.contains_key(&relative) {
        bail!("duplicate or circular managed include");
    }
    let file = open_beneath(root, &relative)?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 || bytes.len() > *budget {
        bail!("managed source closure exceeds byte limit");
    }
    *budget -= bytes.len();
    let content = std::str::from_utf8(&bytes)?;
    let (playbook, includes) = parse_content(content)?;
    closure.files.insert(relative.clone(), bytes);
    for path in playbook.config.resources.values() {
        resource_relative(path)?;
        let resource = normalize_relative(
            &relative
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(path),
        )?;
        if closure.files.contains_key(&resource) {
            bmux_error::ensure!(
                closure.resources.contains(&resource),
                "resource cannot also be a playbook script"
            );
        } else {
            bmux_error::ensure!(
                closure.files.len() < 128,
                "managed resource file limit exceeded"
            );
            let file = open_beneath(root, &resource)?;
            let mut data = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut data)?;
            bmux_error::ensure!(
                data.len() <= 1024 * 1024 && data.len() <= *budget,
                "managed resource byte limit exceeded"
            );
            *budget -= data.len();
            closure.resources.insert(resource.clone());
            closure.files.insert(resource, data);
        }
    }
    for (_, include) in includes {
        let include = relative
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(include);
        read_source_one(root, &include, closure, budget, depth + 1)?;
    }
    Ok(())
}

fn normalize_relative(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => result.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if result.pop() => {}
            _ => bail!("managed source path escapes allowed root"),
        }
    }
    if result.as_os_str().is_empty() {
        bail!("empty managed source path");
    }
    Ok(result)
}

/// Open the regular file `relative` beneath `root`, following no symbolic link.
fn open_beneath(root: &Dir, relative: &Path) -> Result<File> {
    let mut within: Option<Dir> = None;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let directory = within.as_ref().unwrap_or(root);
        if parts.peek().is_some() {
            within = Some(directory.open_dir_at(part.as_os_str())?);
            continue;
        }
        // Opening a pipe would wait for its writer.
        let options = OpenOptions::new()
            .read(true)
            .nofollow(true)
            .nonblocking(true);
        let file = directory.open_file_at(part.as_os_str(), &options)?;
        if !file.metadata()?.is_file() {
            bail!("managed source is not a regular file");
        }
        return Ok(file);
    }
    bail!("empty managed source path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::{PlaybookConfig, PluginConfig, SandboxEnvMode};

    #[test]
    #[cfg_attr(
        windows,
        ignore = "managed sources need directory handles, which are only on Unix"
    )]
    fn resources_are_approved_frozen_and_resolved_relative_to_declaring_include() {
        let dir = switchy_fs::tempdir().unwrap();
        // Resources resolve to canonical paths (a temporary directory may sit behind a symlink,
        // as macOS's /var does), so expect them under the canonical root.
        let root = switchy_fs::sync::canonicalize(dir.path()).unwrap();
        switchy_fs::sync::create_dir(root.as_path().join("nested")).unwrap();
        let source = root.as_path().join("main.dsl");
        switchy_fs::sync::write(&source, "@include nested/child.dsl\nnew-session\n").unwrap();
        switchy_fs::sync::write(
            root.as_path().join("nested/child.dsl"),
            "@resource APP=game.py\n@env-from APP_TOKEN\n",
        )
        .unwrap();
        switchy_fs::sync::write(root.as_path().join("nested/game.py"), "approved bytes").unwrap();
        let approved = source_closure_sha256(&source, root.as_path()).unwrap();
        let frozen = freeze_sources_verified(
            &source,
            root.as_path(),
            &root.as_path().join("frozen"),
            &approved,
        )
        .unwrap();
        let parsed = parse_file_scoped(&frozen, Some(&root.as_path().join("frozen"))).unwrap();
        assert_eq!(
            parsed.config.resources["APP"],
            root.as_path().join("frozen/nested/game.py")
        );
        assert!(parsed.config.env_from.contains("APP_TOKEN"));
        switchy_fs::sync::write(root.as_path().join("nested/game.py"), "changed bytes").unwrap();
        assert_ne!(
            approved,
            source_closure_sha256(&source, root.as_path()).unwrap()
        );
        assert!(
            freeze_sources_verified(
                &source,
                root.as_path(),
                &root.as_path().join("rejected"),
                &approved
            )
            .is_err()
        );
        assert_eq!(
            switchy_fs::sync::read_to_string(&parsed.config.resources["APP"]).unwrap(),
            "approved bytes"
        );
    }

    #[test]
    fn resource_paths_and_environment_bindings_are_validated_without_values() {
        let root = switchy_fs::tempdir().unwrap();
        let source = root.path().join("main.dsl");
        for path in ["/tmp/absolute", "../escape", "missing.py"] {
            switchy_fs::sync::write(&source, format!("@resource APP={path}\nnew-session\n"))
                .unwrap();
            assert!(source_closure_sha256(&source, root.path()).is_err());
        }
        for input in [
            "@env-from PATH\n",
            "@resource BMUX_RUNTIME_DIR=a\n",
            "@env-from TOKEN\n@env TOKEN=literal\n",
            "@resource TOKEN=a\n@env-from TOKEN\n",
        ] {
            assert!(parse_dsl::parse_dsl(input).is_err());
        }
        let (parsed, _) = parse_dsl::parse_dsl("@env-from APP_TOKEN\n").unwrap();
        let resolved = parsed
            .config
            .application_environment(|_| Some("private-value".into()))
            .unwrap();
        assert_eq!(resolved["APP_TOKEN"], "private-value");
        assert!(!format!("{:?}", parsed.config).contains("private-value"));
        assert!(
            parsed
                .config
                .application_environment(|_| None)
                .unwrap()
                .is_empty()
        );
        let (toml, _) = parse_toml::parse_toml(
            "[playbook]\nenv_from=['APP_TOKEN']\n[playbook.resources]\nAPP='game.py'\n",
        )
        .unwrap();
        assert_eq!(toml.config.resources["APP"], Path::new("game.py"));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "managed sources need directory handles, which are only on Unix"
    )]
    fn resource_limits_and_script_aliases_are_rejected() {
        let root = switchy_fs::tempdir().unwrap();
        let source = root.path().join("main.dsl");
        switchy_fs::sync::write(root.path().join("large.bin"), vec![0; 1024 * 1024 + 1]).unwrap();
        switchy_fs::sync::write(&source, "@resource APP=large.bin\nnew-session\n").unwrap();
        assert!(source_closure_sha256(&source, root.path()).is_err());
        switchy_fs::sync::write(&source, "@resource APP=main.dsl\nnew-session\n").unwrap();
        assert!(source_closure_sha256(&source, root.path()).is_err());
        switchy_fs::sync::write(root.path().join("app.bin"), [0, 255, 1]).unwrap();
        switchy_fs::sync::write(
            &source,
            "@resource APP=app.bin OTHER=app.bin\nnew-session\n",
        )
        .unwrap();
        assert!(source_closure_sha256(&source, root.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn resource_symlinks_are_not_approved() {
        let root = switchy_fs::tempdir().unwrap();
        switchy_fs::sync::write(root.path().join("app.py"), "bytes").unwrap();
        switchy_fs::sync::symlink("app.py", root.path().join("link.py")).unwrap();
        let source = root.path().join("main.dsl");
        switchy_fs::sync::write(&source, "@resource APP=link.py\nnew-session\n").unwrap();
        assert!(source_closure_sha256(&source, root.path()).is_err());
    }

    fn default_config() -> PlaybookConfig {
        PlaybookConfig::default()
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "managed sources need directory handles, which are only on Unix"
    )]
    fn approved_closure_rejects_changed_include_and_keeps_verified_bytes() {
        let root = switchy_fs::tempdir().unwrap();
        let main = root.path().join("main.dsl");
        let child = root.path().join("child.dsl");
        switchy_fs::sync::write(&main, "@include child.dsl\n").unwrap();
        switchy_fs::sync::write(&child, "new-session name='approved'\n").unwrap();
        let approved = source_closure_sha256(&main, root.path()).unwrap();
        let frozen_root = root.path().join("frozen");
        let frozen = freeze_sources_verified(&main, root.path(), &frozen_root, &approved).unwrap();
        assert_eq!(
            source_closure_sha256(&frozen, &frozen_root).unwrap(),
            approved
        );
        switchy_fs::sync::write(&child, "new-session name='changed'\n").unwrap();
        assert_ne!(source_closure_sha256(&main, root.path()).unwrap(), approved);
        assert!(
            freeze_sources_verified(&main, root.path(), &root.path().join("rejected"), &approved)
                .is_err()
        );
        assert!(!switchy_fs::exists(root.path().join("rejected")));
        assert_eq!(
            source_closure_sha256(&frozen, &frozen_root).unwrap(),
            approved
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "managed sources need directory handles, which are only on Unix"
    )]
    fn source_snapshot_pins_includes_and_rejects_escape() {
        let root = switchy_fs::tempdir().unwrap();
        let source = root.path().join("deck");
        switchy_fs::sync::create_dir(&source).unwrap();
        let main = source.join("main.playbook");
        switchy_fs::sync::write(&main, "@include child.playbook\n").unwrap();
        switchy_fs::sync::write(source.join("child.playbook"), "new-session name='first'\n")
            .unwrap();
        let frozen = freeze_sources(&main, &source, &root.path().join("frozen")).unwrap();
        switchy_fs::sync::write(
            source.join("child.playbook"),
            "new-session name='changed'\n",
        )
        .unwrap();
        let parsed = parse_file(&frozen).unwrap();
        assert!(parsed.steps[0].to_dsl().contains("first"));
        assert!(normalize_relative(Path::new("../outside")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn source_snapshot_rejects_symlink_include() {
        let root = switchy_fs::tempdir().unwrap();
        let source = root.path().join("deck");
        switchy_fs::sync::create_dir(&source).unwrap();
        let main = source.join("main.playbook");
        switchy_fs::sync::write(&main, "@include child.playbook\n").unwrap();
        let outside = root.path().join("outside");
        switchy_fs::sync::write(&outside, "new-session name='outside'\n").unwrap();
        switchy_fs::sync::symlink(outside, source.join("child.playbook")).unwrap();
        assert!(freeze_sources(&main, &source, &root.path().join("frozen")).is_err());
    }

    // ── shell merging ──────────────────────────────────────────────────

    #[test]
    fn include_fills_shell_when_parent_unset() {
        let mut parent = default_config();
        let included = PlaybookConfig {
            shell: Some("sh".to_string()),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.shell.as_deref(), Some("sh"));
    }

    #[test]
    fn parent_shell_wins_over_included() {
        let mut parent = PlaybookConfig {
            shell: Some("bash".to_string()),
            ..default_config()
        };
        let included = PlaybookConfig {
            shell: Some("sh".to_string()),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.shell.as_deref(), Some("bash"));
    }

    #[test]
    fn first_include_wins_for_shell() {
        let mut parent = default_config();
        let first = PlaybookConfig {
            shell: Some("sh".to_string()),
            ..default_config()
        };
        let second = PlaybookConfig {
            shell: Some("bash".to_string()),
            ..default_config()
        };
        merge_included_config(&mut parent, &first);
        merge_included_config(&mut parent, &second);
        assert_eq!(parent.shell.as_deref(), Some("sh"));
    }

    #[test]
    fn input_profile_include_fills_only_unset_parent() {
        let mut parent = default_config();
        let included = PlaybookConfig {
            input_profile: Some(types::InputProfile::TmuxCompat),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.input_profile, included.input_profile);
        parent.input_profile = Some(types::InputProfile::Vim);
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.input_profile, Some(types::InputProfile::Vim));
    }

    // ── env_mode merging ───────────────────────────────────────────────

    #[test]
    fn include_fills_env_mode_when_parent_unset() {
        let mut parent = default_config();
        let included = PlaybookConfig {
            env_mode: Some(SandboxEnvMode::Clean),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.env_mode, Some(SandboxEnvMode::Clean));
    }

    #[test]
    fn parent_env_mode_wins_over_included() {
        let mut parent = PlaybookConfig {
            env_mode: Some(SandboxEnvMode::Inherit),
            ..default_config()
        };
        let included = PlaybookConfig {
            env_mode: Some(SandboxEnvMode::Clean),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.env_mode, Some(SandboxEnvMode::Inherit));
    }

    // ── env merging ────────────────────────────────────────────────────

    #[test]
    fn include_fills_env_gaps() {
        let mut parent = default_config();
        parent.env.insert("A".into(), "from_parent".into());
        let mut included = default_config();
        included.env.insert("A".into(), "from_include".into());
        included.env.insert("B".into(), "from_include".into());
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.env["A"], "from_parent", "parent value preserved");
        assert_eq!(parent.env["B"], "from_include", "gap filled from include");
    }

    // ── vars merging ───────────────────────────────────────────────────

    #[test]
    fn include_fills_vars_gaps() {
        let mut parent = default_config();
        parent.vars.insert("X".into(), "parent_x".into());
        let mut included = default_config();
        included.vars.insert("X".into(), "include_x".into());
        included.vars.insert("Y".into(), "include_y".into());
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.vars["X"], "parent_x", "parent var preserved");
        assert_eq!(parent.vars["Y"], "include_y", "gap filled from include");
    }

    // ── plugin merging ─────────────────────────────────────────────────

    #[test]
    fn include_appends_plugin_enable() {
        let mut parent = PlaybookConfig {
            plugins: PluginConfig {
                enable: vec!["a".into()],
                disable: vec![],
            },
            ..default_config()
        };
        let included = PlaybookConfig {
            plugins: PluginConfig {
                enable: vec!["a".into(), "b".into()],
                disable: vec!["c".into()],
            },
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert_eq!(parent.plugins.enable, vec!["a", "b"], "dedup + append");
        assert_eq!(parent.plugins.disable, vec!["c"], "disable appended");
    }

    // ── identity fields not merged ─────────────────────────────────────

    #[test]
    fn include_does_not_merge_identity_fields() {
        let mut parent = default_config();
        let included = PlaybookConfig {
            name: Some("included-name".into()),
            description: Some("included-desc".into()),
            ..default_config()
        };
        merge_included_config(&mut parent, &included);
        assert!(parent.name.is_none(), "name should not be merged");
        assert!(
            parent.description.is_none(),
            "description should not be merged"
        );
    }

    // ── end-to-end parse_file include config merging ───────────────────

    #[test]
    fn parse_file_merges_shell_from_include() {
        let fixtures = switchy_fs::tempdir().expect("create private playbook fixtures");
        switchy_fs::sync::write(
            fixtures.path().join("include_setup.dsl"),
            "@shell sh\nnew-session name='included'\nsleep ms=1\n",
        )
        .expect("write included setup");
        switchy_fs::sync::write(
            fixtures.path().join("include_main.dsl"),
            "@include include_setup.dsl\nsleep ms=2\nsleep ms=3\n",
        )
        .expect("write including playbook");
        let playbook = parse_file(&fixtures.path().join("include_main.dsl"))
            .expect("should parse include_main.dsl");
        assert_eq!(
            playbook.config.shell.as_deref(),
            Some("sh"),
            "shell should be merged from the include when the parent has no override"
        );
        assert!(
            playbook.steps.len() >= 4,
            "should have steps from both files"
        );
    }
}
