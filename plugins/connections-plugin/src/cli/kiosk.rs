//! `bmux kiosk ...`: SSH kiosk profiles and tokens (local administration).
use bmux_connections_admin::kiosk;
use bmux_error::Result;
use bmux_plugin_sdk::PluginCommandError;
use bmux_cli_args::Parser;
use std::sync::Arc;

/// Attach with an authorized kiosk grant, provided by the CLI.
pub type KioskAttachPort = Arc<dyn Fn(kiosk::AuthorizedAttach) -> Result<u8> + Send + Sync>;

bmux_cli_args::args! {
pub(super) struct KioskArgs {
    pub(super) command: KioskCommand [subcommand],
}
}

impl Parser for KioskArgs {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new("bmux kiosk"))
    }
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub(super) enum KioskCommand {
    /// Show kiosk profile status and effective defaults
    Status {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Initialize/update kiosk bootstrap files from config
    Init {
        /// Kiosk profile to reconcile (repeatable)
        profile: Vec<String> [.long().value_name("PROFILE").conflicts_with("all_profiles")],
        /// Reconcile all configured profiles
        all_profiles: bool [.long().conflicts_with("profile")],
        /// Preview actions without writing files
        dry_run: bool [.long()],
        /// Skip confirmation prompts
        yes: bool [.long()],
    } [],
    /// Issue a kiosk token scoped to a profile
    IssueToken {
        /// Kiosk profile name
        profile: String [],
        /// Optional session override stored in token
        session: Option<String> [.long()],
        /// Optional token TTL in seconds (defaults to profile/default TTL)
        ttl_secs: Option<u64> [.long()],
        /// Mark token as one-shot (defaults to profile/default `one_shot`)
        one_shot: bool [.long().conflicts_with("multi_use")],
        /// Mark token as reusable until expiry
        multi_use: bool [.long().conflicts_with("one_shot")],
    } [],
    /// Revoke one issued kiosk token by id
    RevokeToken {
        /// Token id to revoke
        token_id: String [],
    } [],
    /// Attach using a kiosk token (intended for forced SSH command)
    Attach {
        /// Kiosk profile name
        profile: String [],
        /// Raw kiosk token
        token: String [.long()],
    } [],
    /// Print generated sshd include text without writing files
    SshPrintConfig {
        /// Kiosk profile to print (repeatable)
        profile: Vec<String> [.long().value_name("PROFILE").conflicts_with("all_profiles")],
        /// Print all configured profiles
        all_profiles: bool [.long().conflicts_with("profile")],
    } [],
}
}

/// Run `kiosk-<leaf>`. Argument errors keep the parser's exit code and text.
pub fn run(
    leaf: &str,
    arguments: &[String],
    attach: &KioskAttachPort,
    target: Option<&str>,
) -> Result<Result<u8>, PluginCommandError> {
    let command = KioskArgs::try_parse_from(
        ["bmux", leaf]
            .into_iter()
            .chain(arguments.iter().map(String::as_str)),
    )
    .map_err(|error| PluginCommandError::new(i32::from(error.exit_code()), error.to_string()))?
    .command;
    Ok(match command {
        KioskCommand::Status { json } => kiosk::run_kiosk_status(json),
        KioskCommand::Init {
            profile,
            all_profiles,
            dry_run,
            yes,
        } => kiosk::run_kiosk_init(&profile, all_profiles, dry_run, yes),
        KioskCommand::IssueToken {
            profile,
            session,
            ttl_secs,
            one_shot,
            multi_use,
        } => kiosk::run_kiosk_issue_token(
            &profile,
            session.as_deref(),
            ttl_secs,
            one_shot,
            multi_use,
        ),
        KioskCommand::RevokeToken { token_id } => kiosk::run_kiosk_revoke_token(&token_id),
        KioskCommand::SshPrintConfig {
            profile,
            all_profiles,
        } => kiosk::run_kiosk_ssh_print_config(&profile, all_profiles),
        KioskCommand::Attach { profile, token } => {
            kiosk::authorize_attach(&profile, &token, target).and_then(|grant| attach(grant))
        }
    })
}
