use bmux_config::{BmuxConfig, ConfigPaths, KioskProfileConfig, KioskRole, KioskSandboxMode};
use bmux_error::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use switchy_digest::Sha256;
use switchy_uuid::{Uuid, uuid::new_v4 as native_v4};

#[derive(Debug, Clone, serde::Serialize)]
struct ResolvedKioskProfile {
    name: String,
    session: Option<String>,
    target: Option<String>,
    role: KioskRole,
    ssh_user: String,
    allow_detach: bool,
    token_ttl_secs: u64,
    one_shot: bool,
    sandbox: KioskSandboxMode,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct KioskTokenStore {
    tokens: BTreeMap<String, KioskTokenRecord>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct KioskTokenRecord {
    token_id: String,
    profile: String,
    session: Option<String>,
    role: KioskRole,
    one_shot: bool,
    issued_at_unix: i64,
    expires_at_unix: i64,
    used_at_unix: Option<i64>,
    revoked_at_unix: Option<i64>,
    secret_sha256_hex: String,
}

pub fn run_kiosk_status(as_json: bool) -> Result<u8> {
    let config = BmuxConfig::load()?;
    let profiles = resolve_profiles(&config);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "enabled": config.kiosk.defaults.enabled,
                "enabled_configured": config.kiosk.defaults.enabled_setting().is_some(),
                "attach_allowed": config.kiosk.defaults.attach_allowed(),
                "profiles": profiles,
            }))
            .context("failed serializing kiosk status json")?
        );
        return Ok(0);
    }

    println!("kiosk: {}", status_line(&config.kiosk.defaults));
    println!("profiles: {}", profiles.len());
    for profile in profiles.values() {
        println!(
            "- {} ssh_user={} role={:?} one_shot={} ttl={}s target={} session={}",
            profile.name,
            profile.ssh_user,
            profile.role,
            profile.one_shot,
            profile.token_ttl_secs,
            profile.target.as_deref().unwrap_or("local"),
            profile.session.as_deref().unwrap_or("-")
        );
    }
    Ok(0)
}

pub fn run_kiosk_issue_token(
    profile: &str,
    session: Option<&str>,
    ttl_secs: Option<u64>,
    one_shot: bool,
    multi_use: bool,
) -> Result<u8> {
    let config = BmuxConfig::load()?;
    let profiles = resolve_profiles(&config);
    let resolved = profiles.get(profile).ok_or_else(|| {
        bmux_error::err!(
            "unknown kiosk profile '{profile}' (known: {})",
            profiles.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;

    let now = current_unix_timestamp();
    let effective_one_shot = if one_shot {
        true
    } else if multi_use {
        false
    } else {
        resolved.one_shot
    };
    let ttl = ttl_secs.unwrap_or(resolved.token_ttl_secs);
    let expires_at_unix = now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX));

    // Credentials must use OS entropy even if another dependency enables simulation.
    let (token_id, token_value, secret_sha256_hex) =
        kiosk_token_material(native_v4(), native_v4(), native_v4());

    let mut store = load_token_store()?;
    store.tokens.insert(
        token_id.clone(),
        KioskTokenRecord {
            token_id: token_id.clone(),
            profile: profile.to_string(),
            session: session
                .map(ToOwned::to_owned)
                .or_else(|| resolved.session.clone()),
            role: resolved.role,
            one_shot: effective_one_shot,
            issued_at_unix: now,
            expires_at_unix,
            used_at_unix: None,
            revoked_at_unix: None,
            secret_sha256_hex,
        },
    );
    save_token_store(&store)?;

    println!("kiosk token issued");
    println!("profile: {profile}");
    println!("token_id: {token_id}");
    println!("expires_at_unix: {expires_at_unix}");
    println!("one_shot: {effective_one_shot}");
    println!();
    println!("token: {token_value}");
    println!();
    println!(
        "authorized_keys example:\nrestrict,command=\"bmux kiosk attach {profile} --token {token_value}\" <public-key>"
    );
    Ok(0)
}

pub fn run_kiosk_revoke_token(token_id: &str) -> Result<u8> {
    let mut store = load_token_store()?;
    let Some(record) = store.tokens.get_mut(token_id) else {
        bmux_error::bail!("kiosk token id not found: {token_id}");
    };
    record.revoked_at_unix = Some(current_unix_timestamp());
    save_token_store(&store)?;
    println!("revoked kiosk token: {token_id}");
    Ok(0)
}

/// Data released only after the token check and consumption write succeed.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct AuthorizedAttach {
    pub target: Option<String>,
    pub allow_detach: bool,
    pub session: Option<String>,
    /// The grant's role: observers attach read-only, and every kiosk
    /// connection stays on the session it opens.
    pub role: KioskRole,
}

impl AuthorizedAttach {
    /// Whether the attachment may only watch.
    #[must_use]
    pub const fn read_only(&self) -> bool {
        matches!(self.role, KioskRole::Observer)
    }
}
pub fn authorize_attach(
    profile: &str,
    token: &str,
    target_override: Option<&str>,
) -> Result<AuthorizedAttach> {
    let config = BmuxConfig::load()?;
    let profiles = resolve_profiles(&config);
    let resolved = profiles.get(profile).ok_or_else(|| {
        bmux_error::err!(
            "unknown kiosk profile '{profile}' (known: {})",
            profiles.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;

    // Refuse before a one-shot token is spent.
    check_attach_allowed(&config.kiosk.defaults)?;
    check_sandbox_supported(profile, resolved.sandbox)?;
    let target = resolve_kiosk_attach_target(profile, resolved.target.as_deref(), target_override)?;

    let (token_id, token_secret) = parse_raw_token(token)?;
    let mut store = load_token_store()?;
    let consumed = consume_token(&mut store, profile, token_id, token_secret)?;
    save_token_store(&store)?;

    Ok(AuthorizedAttach {
        target,
        allow_detach: resolved.allow_detach,
        session: consumed.session,
        // A profile changed to observer after the token was issued narrows
        // the token too; nothing widens it.
        role: if matches!(resolved.role, KioskRole::Observer) {
            KioskRole::Observer
        } else {
            consumed.role
        },
    })
}

/// Kiosk attach is refused only when `kiosk.defaults.enabled` is explicitly
/// `false`; left unset, attach works as it always has (a token is still
/// required).
fn check_attach_allowed(defaults: &bmux_config::KioskDefaultsConfig) -> Result<()> {
    if !defaults.attach_allowed() {
        bmux_error::bail!(
            "kiosk access is disabled by kiosk.defaults.enabled = false in the configuration"
        );
    }
    Ok(())
}

/// What `kiosk status` says about whether kiosk attach is allowed.
fn status_line(defaults: &bmux_config::KioskDefaultsConfig) -> &'static str {
    match defaults.enabled_setting() {
        Some(true) => "enabled",
        Some(false) => "disabled (kiosk.defaults.enabled = false)",
        None => "allowed (kiosk.defaults.enabled is unset; set it to false to refuse kiosk attach)",
    }
}

/// No sandbox is implemented: `auto` and `none` run without one, and a
/// profile asking for a real one is refused rather than run unsandboxed.
fn check_sandbox_supported(profile: &str, sandbox: KioskSandboxMode) -> Result<()> {
    match sandbox {
        KioskSandboxMode::Auto | KioskSandboxMode::None => Ok(()),
        KioskSandboxMode::Container | KioskSandboxMode::Native => bmux_error::bail!(
            "kiosk profile '{profile}' asks for sandbox {sandbox:?}, which is not supported; \
             use sandbox = \"none\""
        ),
    }
}

/// What a consumed token grants.
#[derive(Debug)]
struct ConsumedToken {
    session: Option<String>,
    role: KioskRole,
}
fn consume_token(
    store: &mut KioskTokenStore,
    profile: &str,
    token_id: &str,
    token_secret: &str,
) -> Result<ConsumedToken> {
    let record = store
        .tokens
        .get_mut(token_id)
        .ok_or_else(|| bmux_error::err!("unknown kiosk token id: {token_id}"))?;

    if record.profile != profile {
        bmux_error::bail!("token profile mismatch");
    }
    if record.revoked_at_unix.is_some() {
        bmux_error::bail!("kiosk token is revoked");
    }
    if record.expires_at_unix < current_unix_timestamp() {
        bmux_error::bail!("kiosk token is expired");
    }
    if record.one_shot && record.used_at_unix.is_some() {
        bmux_error::bail!("kiosk token already used");
    }
    let provided_hash = sha256_hex(token_secret.as_bytes());
    if !constant_time_eq(
        provided_hash.as_bytes(),
        record.secret_sha256_hex.as_bytes(),
    ) {
        bmux_error::bail!("invalid kiosk token secret");
    }

    record.used_at_unix = Some(current_unix_timestamp());
    Ok(ConsumedToken {
        session: record.session.clone(),
        role: record.role,
    })
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn resolve_kiosk_attach_target(
    profile: &str,
    profile_target: Option<&str>,
    target_override: Option<&str>,
) -> Result<Option<String>> {
    let target_override = target_override
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(pinned_target) = profile_target {
        if let Some(override_target) = target_override
            && override_target != pinned_target
        {
            bmux_error::bail!(
                "kiosk profile '{profile}' pins target '{pinned_target}' and cannot be overridden by --target '{override_target}'"
            );
        }
        return Ok(Some(pinned_target.to_string()));
    }
    Ok(target_override.map(ToString::to_string))
}

pub fn run_kiosk_init(
    profiles: &[String],
    all_profiles: bool,
    dry_run: bool,
    yes: bool,
) -> Result<u8> {
    let config = BmuxConfig::load()?;
    let resolved_profiles = resolve_profiles(&config);
    let selected_names = select_profiles(&resolved_profiles, profiles, all_profiles)?;
    let selected = selected_names
        .iter()
        .filter_map(|name| resolved_profiles.get(name).cloned())
        .collect::<Vec<_>>();

    let paths = ConfigPaths::default();
    let wrapper_dir = config
        .kiosk
        .files
        .wrapper_dir
        .unwrap_or_else(|| paths.config_dir.join("kiosk/wrappers"));
    let sshd_include_path = config
        .kiosk
        .files
        .sshd_include_path
        .unwrap_or_else(|| paths.config_dir.join("kiosk/sshd_config.generated"));

    let mut write_plan = Vec::new();
    let include = render_sshd_include(&selected, &wrapper_dir);
    write_plan.push((sshd_include_path, include));
    for profile in &selected {
        let script_path = wrapper_dir.join(format!("{}.sh", profile.name));
        write_plan.push((script_path, render_wrapper_script(profile)));
    }

    println!("kiosk init plan:");
    for (path, _) in &write_plan {
        println!("- {}", path.display());
    }

    if dry_run {
        println!("dry-run: no files were written");
        return Ok(0);
    }

    if !yes && !confirm_apply()? {
        println!("kiosk init cancelled");
        return Ok(1);
    }

    for (path, content) in write_plan {
        write_text_file(&path, &content)?;
        if is_shell_script_path(&path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&path)?.permissions();
                perms.set_mode(0o750);
                std::fs::set_permissions(&path, perms).with_context(|| {
                    format!("failed setting executable mode on {}", path.display())
                })?;
            }
        }
    }

    println!("kiosk init complete");
    Ok(0)
}

pub fn run_kiosk_ssh_print_config(profiles: &[String], all_profiles: bool) -> Result<u8> {
    let config = BmuxConfig::load()?;
    let resolved_profiles = resolve_profiles(&config);
    let selected_names = select_profiles(&resolved_profiles, profiles, all_profiles)?;
    let selected = selected_names
        .iter()
        .filter_map(|name| resolved_profiles.get(name).cloned())
        .collect::<Vec<_>>();
    let paths = ConfigPaths::default();
    let wrapper_dir = config
        .kiosk
        .files
        .wrapper_dir
        .unwrap_or_else(|| paths.config_dir.join("kiosk/wrappers"));
    print!("{}", render_sshd_include(&selected, &wrapper_dir));
    Ok(0)
}

fn resolve_profiles(config: &BmuxConfig) -> BTreeMap<String, ResolvedKioskProfile> {
    let mut profiles = BTreeMap::new();
    if config.kiosk.profiles.is_empty() {
        profiles.insert(
            "default".to_string(),
            apply_profile_overrides(
                "default",
                &config.kiosk.defaults,
                &KioskProfileConfig::default(),
            ),
        );
        return profiles;
    }

    for (name, profile) in &config.kiosk.profiles {
        profiles.insert(
            name.clone(),
            apply_profile_overrides(name, &config.kiosk.defaults, profile),
        );
    }
    profiles
}

fn apply_profile_overrides(
    name: &str,
    defaults: &bmux_config::KioskDefaultsConfig,
    profile: &KioskProfileConfig,
) -> ResolvedKioskProfile {
    ResolvedKioskProfile {
        name: name.to_string(),
        session: profile.session.clone(),
        target: profile.target.clone(),
        role: profile.role.unwrap_or(defaults.role),
        ssh_user: profile
            .ssh_user
            .clone()
            .unwrap_or_else(|| defaults.ssh_user.clone()),
        allow_detach: profile.allow_detach.unwrap_or(defaults.allow_detach),
        token_ttl_secs: profile.token_ttl_secs.unwrap_or(defaults.token_ttl_secs),
        one_shot: profile.one_shot.unwrap_or(defaults.one_shot),
        sandbox: profile.sandbox.unwrap_or(defaults.sandbox),
    }
}

fn select_profiles(
    resolved: &BTreeMap<String, ResolvedKioskProfile>,
    profiles: &[String],
    all_profiles: bool,
) -> Result<Vec<String>> {
    if all_profiles || profiles.is_empty() {
        return Ok(resolved.keys().cloned().collect());
    }

    let available: BTreeSet<&str> = resolved.keys().map(String::as_str).collect();
    for profile in profiles {
        if !available.contains(profile.as_str()) {
            bmux_error::bail!(
                "unknown kiosk profile '{profile}' (known: {})",
                resolved.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
    }
    Ok(profiles.to_vec())
}

fn render_sshd_include(profiles: &[ResolvedKioskProfile], wrapper_dir: &Path) -> String {
    let mut by_user: BTreeMap<String, Vec<&ResolvedKioskProfile>> = BTreeMap::new();
    for profile in profiles {
        by_user
            .entry(profile.ssh_user.clone())
            .or_default()
            .push(profile);
    }

    let mut out = String::new();
    out.push_str("# Generated by bmux kiosk init\n");
    out.push_str("# Include this from sshd_config with: Include /path/to/this/file\n\n");
    for (ssh_user, user_profiles) in by_user {
        let primary = user_profiles
            .iter()
            .find(|profile| profile.name == "default")
            .copied()
            .unwrap_or(user_profiles[0]);
        let wrapper = wrapper_dir.join(format!("{}.sh", primary.name));
        let _ = writeln!(out, "Match User {ssh_user}");
        out.push_str("    PasswordAuthentication no\n");
        out.push_str("    KbdInteractiveAuthentication no\n");
        out.push_str("    PubkeyAuthentication yes\n");
        out.push_str("    AuthenticationMethods publickey\n");
        out.push_str("    PermitTTY yes\n");
        out.push_str("    PermitUserRC no\n");
        out.push_str("    X11Forwarding no\n");
        out.push_str("    AllowTcpForwarding no\n");
        out.push_str("    AllowAgentForwarding no\n");
        out.push_str("    PermitTunnel no\n");
        out.push_str("    GatewayPorts no\n");
        let _ = writeln!(out, "    ForceCommand {}", wrapper.display());
        if user_profiles.len() > 1 {
            let profile_names = user_profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "    # multiple profiles share this user: {profile_names} (ForceCommand uses '{}')",
                primary.name
            );
        }
        out.push('\n');
    }
    out
}

fn render_wrapper_script(profile: &ResolvedKioskProfile) -> String {
    format!(
        "#!/bin/sh\nset -eu\nif [ -z \"${{BMUX_KIOSK_TOKEN:-}}\" ]; then\n  printf '%s\\n' \"BMUX_KIOSK_TOKEN is required\" >&2\n  exit 64\nfi\nexec bmux kiosk attach {profile} --token \"$BMUX_KIOSK_TOKEN\"\n",
        profile = profile.name
    )
}

fn confirm_apply() -> Result<bool> {
    if !io::stdin().is_terminal() {
        bmux_error::bail!("kiosk init requires --yes in non-interactive mode");
    }
    print!("Apply kiosk init changes? [y/N]: ");
    io::stdout()
        .flush()
        .context("failed flushing kiosk init prompt")?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .context("failed reading kiosk init confirmation")?;
    let normalized = input.trim().to_ascii_lowercase();
    Ok(normalized == "y" || normalized == "yes")
}

fn write_text_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed creating parent directory {}", parent.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("failed writing {}", path.display()))
}

fn is_shell_script_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "sh")
}

// Keep the k1 credential and its persisted verifier on the same encoding path.
fn kiosk_token_material(id: Uuid, first: Uuid, second: Uuid) -> (String, String, String) {
    let secret = format!("{}{}", first.simple(), second.simple());
    let digest = sha256_hex(secret.as_bytes());
    (id.to_string(), format!("k1.{id}.{secret}"), digest)
}

fn parse_raw_token(token: &str) -> Result<(&str, &str)> {
    let mut parts = token.splitn(3, '.');
    let prefix = parts.next().unwrap_or_default();
    let token_id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    if prefix != "k1" || token_id.is_empty() || secret.is_empty() {
        bmux_error::bail!("invalid kiosk token format");
    }
    Ok((token_id, secret))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn load_token_store() -> Result<KioskTokenStore> {
    let path = token_store_path(&ConfigPaths::default());
    if !path.exists() {
        return Ok(KioskTokenStore::default());
    }
    let bytes =
        std::fs::read(&path).with_context(|| format!("failed reading {}", path.display()))?;
    serde_json::from_slice::<KioskTokenStore>(&bytes)
        .with_context(|| format!("failed parsing {}", path.display()))
}

fn save_token_store(store: &KioskTokenStore) -> Result<()> {
    let path = token_store_path(&ConfigPaths::default());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed creating token store dir {}", parent.display()))?;
    }
    let encoded =
        serde_json::to_vec_pretty(store).context("failed serializing kiosk token store")?;
    std::fs::write(&path, encoded).with_context(|| format!("failed writing {}", path.display()))
}

fn token_store_path(paths: &ConfigPaths) -> PathBuf {
    paths.state_dir().join("runtime").join("kiosk-tokens.json")
}

fn current_unix_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn k1_credential_and_stored_verifier_match_legacy_bytes() {
        let (id, token, verifier) = kiosk_token_material(
            Uuid::from_u128(0x00112233_4455_4677_8899_aabbccddeeff),
            Uuid::from_u128(0x01234567_89ab_4def_8123_456789abcdef),
            Uuid::from_u128(0xfedcba98_7654_4321_bedc_ba9876543210),
        );
        let secret = "0123456789ab4def8123456789abcdeffedcba9876544321bedcba9876543210";
        assert_eq!(id, "00112233-4455-4677-8899-aabbccddeeff");
        assert_eq!(token, format!("k1.{id}.{secret}"));
        assert_eq!(
            verifier,
            "f06567c5bd3e93abd7b532f11bdaa40780b3dce82c10dc2268e244b499bef546"
        );
        assert_eq!(parse_raw_token(&token).unwrap(), (id.as_str(), secret));
    }

    #[test]
    fn only_a_matching_live_secret_consumes_a_single_use_token() {
        let mut store = KioskTokenStore::default();
        store.tokens.insert(
            "id".into(),
            KioskTokenRecord {
                token_id: "id".into(),
                profile: "fixture".into(),
                session: Some("selected".into()),
                role: KioskRole::Observer,
                one_shot: true,
                issued_at_unix: 0,
                expires_at_unix: i64::MAX,
                used_at_unix: None,
                revoked_at_unix: None,
                secret_sha256_hex: sha256_hex(b"fixture secret"),
            },
        );
        assert_eq!(
            consume_token(&mut store, "other", "id", "fixture secret")
                .unwrap_err()
                .to_string(),
            "token profile mismatch"
        );
        assert_eq!(
            consume_token(&mut store, "fixture", "id", "wrong")
                .unwrap_err()
                .to_string(),
            "invalid kiosk token secret"
        );
        assert!(store.tokens["id"].used_at_unix.is_none());
        let consumed = consume_token(&mut store, "fixture", "id", "fixture secret").unwrap();
        assert_eq!(consumed.session.as_deref(), Some("selected"));
        assert_eq!(consumed.role, KioskRole::Observer);
        assert_eq!(
            consume_token(&mut store, "fixture", "id", "fixture secret")
                .unwrap_err()
                .to_string(),
            "kiosk token already used"
        );
    }
    #[test]
    fn only_an_explicit_false_refuses_kiosk_attach() {
        let unset = bmux_config::KioskDefaultsConfig::default();
        assert!(check_attach_allowed(&unset).is_ok());
        assert!(status_line(&unset).starts_with("allowed"));
        let enabled = bmux_config::KioskDefaultsConfig::default().with_configured_enabled(true);
        assert!(check_attach_allowed(&enabled).is_ok());
        assert_eq!(status_line(&enabled), "enabled");
        let disabled = bmux_config::KioskDefaultsConfig::default().with_configured_enabled(false);
        assert!(check_attach_allowed(&disabled).is_err());
        assert!(status_line(&disabled).starts_with("disabled"));
    }

    #[test]
    fn only_unsandboxed_modes_are_accepted() {
        assert!(check_sandbox_supported("p", KioskSandboxMode::Auto).is_ok());
        assert!(check_sandbox_supported("p", KioskSandboxMode::None).is_ok());
        assert!(check_sandbox_supported("p", KioskSandboxMode::Container).is_err());
        assert!(check_sandbox_supported("p", KioskSandboxMode::Native).is_err());
    }

    #[test]
    fn constant_time_eq_compares_whole_values() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn kiosk_attach_target_uses_profile_pin_when_present() {
        let resolved = resolve_kiosk_attach_target("demo", Some("prod-ssh"), None)
            .expect("target resolution should succeed");
        assert_eq!(resolved.as_deref(), Some("prod-ssh"));
    }

    #[test]
    fn kiosk_attach_target_rejects_conflicting_cli_override() {
        let error = resolve_kiosk_attach_target("demo", Some("prod-ssh"), Some("staging-ssh"))
            .expect_err("conflicting override should fail");
        assert!(
            error
                .to_string()
                .contains("cannot be overridden by --target 'staging-ssh'")
        );
    }

    #[test]
    fn kiosk_attach_target_uses_cli_override_without_profile_pin() {
        let resolved = resolve_kiosk_attach_target("demo", None, Some("tls://demo.example.com"))
            .expect("target resolution should succeed");
        assert_eq!(resolved.as_deref(), Some("tls://demo.example.com"));
    }
}
