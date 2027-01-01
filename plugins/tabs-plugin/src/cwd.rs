//! Tabs-owned configuration for fresh-shell directory selection.
//!
//! Parsing does not touch the filesystem: paths belong to the execution host.
//! Runtime resolution and explicit command overrides are separate operations.

use bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::{self, InitialShellOptions, SpawnError};
use serde::{Deserialize, Serialize};
use std::future::Future;

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CwdSettings {
    #[serde(default)]
    pub new_pane: DirectoryPolicy,
    #[serde(default)]
    pub new_tab: DirectoryPolicy,
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "kebab-case", deny_unknown_fields)]
pub enum DirectoryPolicy {
    #[default]
    RuntimeDefault,
    Home,
    Path {
        path: String,
    },
    SourcePane {
        fallback: DirectoryFallback,
    },
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DirectoryFallback {
    Home,
    RuntimeDefault,
}

impl CwdSettings {
    pub fn parse(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let Some(value) = settings.and_then(|settings| settings.get("cwd")) else {
            return Ok(Self::default());
        };
        for operation in ["new_pane", "new_tab"] {
            if let Some(policy) = value.get(operation).and_then(bmux_toml::Value::as_table) {
                let source = policy.get("source").and_then(bmux_toml::Value::as_str);
                for key in policy.keys() {
                    let allowed = key == "source"
                        || (key == "path" && source == Some("path"))
                        || (key == "fallback" && source == Some("source-pane"));
                    if !allowed {
                        return Err(format!("invalid tabs cwd.{operation} field: {key}"));
                    }
                }
            }
        }
        let settings: Self = bmux_toml::from_value(value.clone())
            .map_err(|error| format!("invalid tabs cwd settings: {error}"))?;
        settings.new_pane.validate("new_pane")?;
        settings.new_tab.validate("new_tab")?;
        Ok(settings)
    }
}

/// Resolve only the explicitly captured source; never consult runtime-global focus.
pub async fn resolve_split_options(
    caller: &impl crate::Host,
    policy: &DirectoryPolicy,
    session_id: switchy_uuid::Uuid,
    target: Option<switchy_uuid::Uuid>,
) -> Result<InitialShellOptions, String> {
    let cwd = match policy {
        DirectoryPolicy::RuntimeDefault => None,
        DirectoryPolicy::Path { path } => Some(path.clone()),
        DirectoryPolicy::Home => Some(resolve_home(caller, session_id).await?),
        DirectoryPolicy::SourcePane { fallback } => {
            let observation = match target {
                Some(pane_id) => {
                    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller);
                    let source = pane_runtime_spawn_v1::client::capture_source(
                        &mut client,
                        session_id,
                        pane_id,
                    )
                    .await
                    .map_err(|error| format!("capture source service failed: {error}"))?;
                    Some(match source {
                        Ok(source) => {
                            pane_runtime_spawn_v1::client::observe_directory(&mut client, source)
                                .await
                                .map_err(|error| {
                                    format!("observe directory service failed: {error}")
                                })?
                        }
                        Err(error) => Err(error),
                    })
                }
                None => None,
            };
            match observation {
                Some(Ok(observation)) => Some(observation.path),
                None
                | Some(Err(
                    SpawnError::SourceUnavailable
                    | SpawnError::StaleExecution
                    | SpawnError::ObservationUnavailable
                    | SpawnError::ObservationTimeout,
                )) => match fallback {
                    DirectoryFallback::RuntimeDefault => None,
                    DirectoryFallback::Home => Some(resolve_home(caller, session_id).await?),
                },
                Some(Err(error)) => return Err(format!("source directory failed: {error:?}")),
            }
        }
    };
    Ok(InitialShellOptions { cwd })
}

/// Resolve policies when no attachment-local source was captured. Only home
/// resolution needs a session authorization context; fixed paths and the runtime
/// default must remain usable without an existing execution.
pub async fn resolve_without_source<F: Future<Output = Result<switchy_uuid::Uuid, String>>>(
    caller: &impl crate::Host,
    policy: &DirectoryPolicy,
    session: impl FnOnce() -> F,
) -> Result<InitialShellOptions, String> {
    let cwd = match policy {
        DirectoryPolicy::Path { path } => Some(path.clone()),
        DirectoryPolicy::RuntimeDefault
        | DirectoryPolicy::SourcePane {
            fallback: DirectoryFallback::RuntimeDefault,
        } => None,
        DirectoryPolicy::Home
        | DirectoryPolicy::SourcePane {
            fallback: DirectoryFallback::Home,
        } => Some(resolve_home(caller, session().await?).await?),
    };
    Ok(InitialShellOptions { cwd })
}

/// Explain through the same read-only resolver used by creation. This does not
/// claim that a resolved path has passed execution-side startup validation.
pub async fn explain<F: Future<Output = Result<switchy_uuid::Uuid, String>>>(
    caller: &impl crate::Host,
    operation: &str,
    policy: &DirectoryPolicy,
    source: Option<(switchy_uuid::Uuid, switchy_uuid::Uuid)>,
    session: impl FnOnce() -> F,
) -> serde_json::Value {
    let result = if let Some((session_id, pane_id)) = source {
        resolve_split_options(caller, policy, session_id, Some(pane_id)).await
    } else {
        resolve_without_source(caller, policy, session).await
    };
    serde_json::json!({
        "operation": operation,
        "policy": policy,
        "source": source.map(|(session, pane)| serde_json::json!({"session_id": session, "pane_id": pane})),
        "cwd": result.as_ref().ok().and_then(|options| options.cwd.as_deref()),
        "error": result.err(),
        "creation_validated": false,
    })
}

async fn resolve_home(
    caller: &impl crate::Host,
    session_id: switchy_uuid::Uuid,
) -> Result<String, String> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller);
    pane_runtime_spawn_v1::client::home_directory(&mut client, session_id)
        .await
        .map_err(|error| format!("execution home service failed: {error}"))?
        .map_err(|error| format!("execution home unavailable: {error:?}"))
}

impl DirectoryPolicy {
    pub fn explicit_path(path: String) -> Result<Self, String> {
        let policy = Self::Path { path };
        policy.validate("explicit")?;
        Ok(policy)
    }

    fn validate(&self, operation: &str) -> Result<(), String> {
        if let Self::Path { path } = self
            && (!switchy_fs::is_absolute(path) || path.contains('\0'))
        {
            return Err(format!(
                "tabs cwd.{operation}.path must be an absolute path without NUL bytes"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::ServiceCaller;

    /// What an absolute path starts with on this host.
    const ROOT: &str = if cfg!(windows) { "C:/" } else { "/" };

    fn no_selection_query() -> std::future::Ready<Result<switchy_uuid::Uuid, String>> {
        panic!("headless runtime fallback needs no selection query")
    }

    fn no_unrelated_session() -> std::future::Ready<Result<switchy_uuid::Uuid, String>> {
        panic!("must not resolve an unrelated session")
    }

    #[switchy_async::test]
    async fn explanation_reuses_headless_resolution_without_side_effects() {
        let report = explain(
            &NoCalls,
            "pane",
            &DirectoryPolicy::SourcePane {
                fallback: DirectoryFallback::RuntimeDefault,
            },
            None,
            no_selection_query,
        )
        .await;
        assert!(report["cwd"].is_null());
        assert!(report["error"].is_null());
        assert_eq!(report["creation_validated"], false);
        assert_eq!(report["policy"]["source"], "source-pane");
        assert_eq!(report["policy"]["fallback"], "runtime-default");
    }

    #[switchy_async::test]
    async fn source_independent_policies_do_not_require_an_existing_session() {
        for (policy, expected) in [
            (
                DirectoryPolicy::Path {
                    path: "/execution/project".into(),
                },
                Some("/execution/project"),
            ),
            (DirectoryPolicy::RuntimeDefault, None),
            (
                DirectoryPolicy::SourcePane {
                    fallback: DirectoryFallback::RuntimeDefault,
                },
                None,
            ),
        ] {
            let options = resolve_without_source(&NoCalls, &policy, no_unrelated_session)
                .await
                .unwrap();
            assert_eq!(options.cwd.as_deref(), expected);
        }
    }

    #[test]
    fn explicit_directory_rejects_invalid_paths_without_local_existence_check() {
        assert!(DirectoryPolicy::explicit_path("relative".into()).is_err());
        assert!(DirectoryPolicy::explicit_path(format!("{ROOT}invalid\0path")).is_err());
        let path = format!("{ROOT}execution-only/path");
        assert_eq!(
            DirectoryPolicy::explicit_path(path.clone()).unwrap(),
            DirectoryPolicy::Path { path }
        );
    }

    #[derive(Clone)]
    struct NoCalls;

    impl ServiceCaller for NoCalls {
        crate::sync_test_service_route!();

        fn execute_kernel_request(
            &self,
            _request: bmux_ipc::Request,
        ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
            panic!("directory policy must not bypass generated services")
        }

        fn call_service_raw(
            &self,
            _capability: &str,
            _kind: bmux_plugin_sdk::ServiceKind,
            _interface: &str,
            _operation: &str,
            _payload: Vec<u8>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            panic!("no source must not query global focus or mutate resources")
        }
    }

    #[switchy_async::test]
    async fn headless_source_falls_back_without_querying_global_focus() {
        let policy = DirectoryPolicy::SourcePane {
            fallback: DirectoryFallback::RuntimeDefault,
        };
        assert_eq!(
            resolve_split_options(&NoCalls, &policy, switchy_uuid::Uuid::nil(), None)
                .await
                .unwrap()
                .cwd,
            None
        );
    }

    #[switchy_async::test]
    async fn fixed_directory_is_forwarded_without_local_filesystem_lookup() {
        let path = "/execution-host-only/project".to_string();
        let policy = DirectoryPolicy::Path { path: path.clone() };
        assert_eq!(
            resolve_split_options(&NoCalls, &policy, switchy_uuid::Uuid::nil(), None)
                .await
                .unwrap()
                .cwd,
            Some(path)
        );
    }

    #[derive(Clone)]
    struct HomeAuthority;
    impl ServiceCaller for HomeAuthority {
        crate::sync_test_service_route!();

        fn execute_kernel_request(
            &self,
            _: bmux_ipc::Request,
        ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
            panic!("home must use generated transport")
        }
        fn call_service_raw(
            &self,
            capability: &str,
            _: bmux_plugin_sdk::ServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            let payload = bmux_plugin_sdk::service_contract::decode_for(interface, <bmux_pane_runtime_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface).expect("generated mock contract"), &payload)?.to_vec();
            let response = {
                assert_eq!(capability, "bmux.pane_runtime.spawn.v1");
                assert_eq!(interface, "pane-runtime-spawn-v1");
                assert_eq!(operation, "home-directory");
                let request: pane_runtime_spawn_v1::client::HomeDirectoryRequest =
                    bmux_plugin_sdk::decode_service_message(&payload)?;
                assert_eq!(request.session_id, switchy_uuid::Uuid::nil());
                bmux_plugin_sdk::encode_service_message(&Ok::<String, SpawnError>(
                    "/execution-authority/home".into(),
                ))?
            };
            Ok(bmux_plugin_sdk::service_contract::encode_response(
                &response,
            ))
        }
    }

    #[switchy_async::test]
    async fn home_and_headless_home_fallback_use_execution_authority() {
        for policy in [
            DirectoryPolicy::Home,
            DirectoryPolicy::SourcePane {
                fallback: DirectoryFallback::Home,
            },
        ] {
            assert_eq!(
                resolve_split_options(&HomeAuthority, &policy, switchy_uuid::Uuid::nil(), None)
                    .await
                    .unwrap()
                    .cwd
                    .as_deref(),
                Some("/execution-authority/home")
            );
        }
    }

    fn parse(value: &str) -> Result<CwdSettings, String> {
        CwdSettings::parse(Some(
            &bmux_toml::from_str::<bmux_toml::Value>(value).unwrap(),
        ))
    }

    #[test]
    fn absent_settings_preserve_runtime_default_independently() {
        assert_eq!(CwdSettings::parse(None).unwrap(), CwdSettings::default());
        let settings = parse("[cwd.new_pane]\nsource = 'home'").unwrap();
        assert_eq!(settings.new_pane, DirectoryPolicy::Home);
        assert_eq!(settings.new_tab, DirectoryPolicy::RuntimeDefault);
    }

    #[test]
    fn pane_and_tab_policies_are_independent() {
        let settings = parse(&format!(
            "[cwd.new_pane]\nsource = 'source-pane'\nfallback = 'home'\n\
             [cwd.new_tab]\nsource = 'path'\npath = '{ROOT}work/project'"
        ))
        .unwrap();
        assert_eq!(
            settings.new_pane,
            DirectoryPolicy::SourcePane {
                fallback: DirectoryFallback::Home
            }
        );
        assert_eq!(
            settings.new_tab,
            DirectoryPolicy::Path {
                path: format!("{ROOT}work/project")
            }
        );
    }

    #[test]
    fn inherited_directory_requires_an_explicit_nonrecursive_fallback() {
        for value in [
            "source = 'source-pane'",
            "source = 'source-pane'\nfallback = 'source-pane'",
            "source = 'source-pane'\nfallback = 'path'",
        ] {
            assert!(parse(&format!("[cwd.new_pane]\n{value}")).is_err());
        }
        assert!(
            parse("[cwd.new_pane]\nsource = 'source-pane'\nfallback = 'runtime-default'").is_ok()
        );
    }

    #[test]
    fn invalid_or_ambiguous_settings_are_not_silently_ignored() {
        for value in [
            "source = 'unknown'",
            "source = 'path'",
            "source = 'path'\npath = 'relative'",
            "source = 'path'\npath = '~/project'",
            "source = 'path'\npath = '$HOME/project'",
            "source = 'home'\npath = '/ignored'",
            "source = 'home'\nfallback = 'runtime-default'",
            "source = 'runtime-default'\nextra = true",
        ] {
            assert!(
                parse(&format!("[cwd.new_tab]\n{value}")).is_err(),
                "{value}"
            );
        }
        assert!(parse("[cwd.new_workspace]\nsource = 'home'").is_err());
    }

    #[test]
    fn path_existence_is_not_checked_on_the_config_reading_host() {
        assert!(
            parse(&format!(
                "[cwd.new_tab]\nsource = 'path'\npath = '{ROOT}execution-host-only'"
            ))
            .is_ok()
        );
    }
}
