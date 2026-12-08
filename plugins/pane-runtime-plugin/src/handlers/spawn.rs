//! Authoritative access checks for execution-directory queries.
use bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::SpawnError;
use bmux_plugin_sdk::NativeServiceContext;
use switchy_uuid::Uuid;

pub(super) fn home_directory() -> Result<String, SpawnError> {
    validate_home_directory(std::env::home_dir())
}

fn validate_home_directory(home: Option<std::path::PathBuf>) -> Result<String, SpawnError> {
    let home = home.ok_or(SpawnError::SourceUnavailable)?;
    let path = home.to_str().ok_or_else(|| SpawnError::InvalidDirectory {
        path: home.to_string_lossy().into_owned(),
        reason: "execution home directory is not UTF-8".into(),
    })?;
    if !home.is_absolute() || !crate::files::is_dir(&home) {
        return Err(SpawnError::InvalidDirectory {
            path: path.into(),
            reason: "execution home must be an available absolute directory".into(),
        });
    }
    Ok(path.into())
}

fn check_read_identity(
    permissions_enabled: bool,
    caller: Option<Uuid>,
    provenance: &bmux_plugin::StreamOrigin,
) -> Result<Option<Uuid>, SpawnError> {
    use bmux_plugin::StreamOrigin as StreamProvenance;
    if matches!(
        provenance,
        StreamProvenance::Invalid | StreamProvenance::HostInternal
    ) {
        return Err(SpawnError::Denied {
            reason: "trusted caller provenance unavailable or revoked".into(),
        });
    }
    if !permissions_enabled {
        return if matches!(provenance, StreamProvenance::Local) {
            Ok(None)
        } else {
            Err(SpawnError::Denied {
                reason: "remote execution requires resource authorization".into(),
            })
        };
    }
    caller.map(Some).ok_or_else(|| SpawnError::Denied {
        reason: "directory query requires caller identity when permissions are enabled".into(),
    })
}

pub async fn authorize_read(
    ctx: &NativeServiceContext,
    session_id: Uuid,
) -> Result<(), SpawnError> {
    authorize_session(ctx, session_id, "read").await
}

/// Authorize creating `session_id` for `ctx`'s caller, awaiting the
/// permissions plugin's verdict.
pub(super) async fn authorize_creation(
    ctx: &NativeServiceContext,
    session_id: Uuid,
    action: &str,
) -> Result<(), SpawnError> {
    if ctx.cancellation.is_cancelled() {
        return Err(SpawnError::LaunchFailed {
            reason: "creation request cancelled".into(),
        });
    }
    match policy_subject(ctx)? {
        None => Ok(()),
        Some(subject) => check_policy(ctx, session_id, action, subject).await,
    }
}

/// [`authorize_creation`] as a shareable check of any session id, for the
/// launch steps that authorize again as they go.
pub(super) fn creation_authorizer(
    ctx: &NativeServiceContext,
) -> impl Fn(Uuid) -> crate::runtime::execution::Authorization + Send + Sync + 'static {
    let ctx = ctx.clone();
    move |session_id| {
        let ctx = ctx.clone();
        Box::pin(async move {
            authorize_creation(&ctx, session_id, "session.create")
                .await
                .map_err(crate::runtime::spawn_failure)
        })
    }
}

/// Authorize `action` on `session_id` for `ctx`'s caller, awaiting the
/// permissions plugin's verdict (none is asked without one: local
/// single-user behavior).
pub(super) async fn authorize_session(
    ctx: &NativeServiceContext,
    session_id: Uuid,
    action: &str,
) -> Result<(), SpawnError> {
    let Some(subject) = policy_subject(ctx)? else {
        return Ok(());
    };
    check_policy(ctx, session_id, action, subject).await
}

/// [`authorize_session`] for a re-check made while a synchronous lock is held
/// (a resize holds its execution's capture order across its re-check), asking
/// the permissions plugin through the invocation's synchronous host route.
pub(super) fn authorize_session_held(
    ctx: &NativeServiceContext,
    session_id: Uuid,
    action: &str,
) -> Result<(), SpawnError> {
    let Some(subject) = policy_subject(ctx)? else {
        return Ok(());
    };
    bmux_plugin::block_on_typed_dispatch(check_policy(ctx, session_id, action, subject))
}

/// Who the permissions plugin is asked about (the caller's client and
/// principal), or `None` for the local single-user fallback.
fn policy_subject(ctx: &NativeServiceContext) -> Result<Option<(Uuid, Uuid)>, SpawnError> {
    use bmux_plugin::StreamOrigin as StreamProvenance;
    // Never infer local from absent admission, missing plugins, or wire identity.
    let provenance = caller_provenance(ctx)?;
    let permissions_enabled = ctx
        .enabled_plugins
        .iter()
        .any(|id| id == "bmux.permissions");
    let Some(client_id) =
        check_read_identity(permissions_enabled, ctx.caller_client_id, &provenance)?
    else {
        return Ok(None);
    };
    let principal = match provenance {
        StreamProvenance::Admitted { subject_id, .. } => subject_id,
        // The permissions service derives local identity from its own host
        // context; this required legacy request field grants no authority.
        StreamProvenance::Local => client_id,
        StreamProvenance::Invalid | StreamProvenance::HostInternal => {
            return Err(SpawnError::Denied {
                reason: "trusted caller provenance invalid".into(),
            });
        }
    };
    Ok(Some((client_id, principal)))
}

async fn check_policy(
    ctx: &NativeServiceContext,
    session_id: Uuid,
    action: &str,
    (client_id, principal): (Uuid, Uuid),
) -> Result<(), SpawnError> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new(ctx);
    let response = bmux_permissions_plugin_api::session_policy_state::client::check(
        &mut client,
        session_id,
        None,
        client_id,
        principal,
        action.into(),
        None,
        None,
        None,
    )
    .await
    .map_err(|error| format!("directory policy check failed: {error}"));
    enforce_read_policy(response.map(|response| (response.allowed, response.reason)))
}

// Host-bound origin comes from the invocation itself, never from a domain
// service: asking clients-identity is not an admitted route, so admitted
// streams (paired terminals) could never reach pane execution.
pub(super) fn caller_provenance(
    ctx: &NativeServiceContext,
) -> Result<bmux_plugin::StreamOrigin, SpawnError> {
    use bmux_plugin::ServiceCaller as _;
    ctx.current_stream_origin()
        .map_err(|error| SpawnError::Denied {
            reason: format!("trusted provenance unavailable: {error}"),
        })
}

fn enforce_read_policy(response: Result<(bool, Option<String>), String>) -> Result<(), SpawnError> {
    let (allowed, reason) = response.map_err(|reason| SpawnError::Denied { reason })?;
    if allowed {
        Ok(())
    } else {
        Err(SpawnError::Denied {
            reason: reason.unwrap_or_else(|| "directory access denied".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_home_requires_an_available_absolute_utf8_directory() {
        assert_eq!(
            validate_home_directory(None),
            Err(SpawnError::SourceUnavailable)
        );
        assert!(matches!(
            validate_home_directory(Some("relative-home".into())),
            Err(SpawnError::InvalidDirectory { .. })
        ));
        let root = std::env::temp_dir();
        assert_eq!(
            validate_home_directory(Some(root.clone())).unwrap(),
            root.to_str().unwrap()
        );
        assert!(matches!(
            validate_home_directory(Some(root.join(crate::ids::new_uuid().to_string()))),
            Err(SpawnError::InvalidDirectory { .. })
        ));
    }

    #[test]
    fn policy_denial_and_service_failure_never_become_local_fallback() {
        assert_eq!(enforce_read_policy(Ok((true, None))), Ok(()));
        for (response, expected) in [
            (
                Ok((false, Some("explicit denial".into()))),
                "explicit denial",
            ),
            (Ok((false, None)), "directory access denied"),
            (
                Err("unsupported policy operation".into()),
                "unsupported policy operation",
            ),
            (
                Err("policy service unavailable".into()),
                "policy service unavailable",
            ),
        ] {
            assert_eq!(
                enforce_read_policy(response),
                Err(SpawnError::Denied {
                    reason: expected.into()
                })
            );
        }
    }

    #[test]
    fn local_fallback_only_applies_to_missing_permissions() {
        use bmux_plugin::StreamOrigin as StreamProvenance;
        let caller = crate::ids::new_uuid();
        let local = StreamProvenance::Local;
        let remote = StreamProvenance::Admitted {
            subject_id: crate::ids::new_uuid(),
            connection_id: crate::ids::new_uuid(),
        };
        assert_eq!(check_read_identity(false, None, &local), Ok(None));
        assert_eq!(check_read_identity(false, Some(caller), &local), Ok(None));
        assert_eq!(
            check_read_identity(true, Some(caller), &local),
            Ok(Some(caller))
        );
        assert!(matches!(
            check_read_identity(true, None, &local),
            Err(SpawnError::Denied { .. })
        ));
        assert!(check_read_identity(false, Some(caller), &remote).is_err());
        assert!(check_read_identity(false, None, &StreamProvenance::Invalid).is_err());
        assert!(check_read_identity(true, Some(caller), &StreamProvenance::Invalid).is_err());
        assert_eq!(
            check_read_identity(true, Some(caller), &remote),
            Ok(Some(caller))
        );
    }
}
