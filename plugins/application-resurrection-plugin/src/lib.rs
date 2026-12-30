//! Plugin-owned application resurrection lifecycle and local host transport.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_application_resurrection_plugin_api::export_schema,
            crate_path: ::bmux_application_resurrection_plugin_api,
        },
    }
}

pub mod execution;
#[cfg(unix)]
mod host;
#[cfg(unix)]
mod process;
mod recovery;
/// Local shell lifecycle callbacks using the ordinary BMUX executable.
#[cfg(unix)]
pub mod shell;
#[cfg(unix)]
mod slow_wait;

/// Elsewhere no host is ever active, so its operations never run; this
/// stand-in only keeps the provider bodies shared.
#[cfg(not(unix))]
mod host {
    use bmux_application_resurrection_plugin_api::resurrection_launch_v2::PreparedLaunch;

    pub enum Host {}

    pub enum IdentityCheck<'a> {
        #[allow(
            dead_code,
            reason = "shared provider code builds it; only the Unix host reads it"
        )]
        Expected(Option<&'a str>),
    }

    impl Host {
        pub fn prepare(&self, _: &str, _: bool, _: bool, _: bool) -> Result<String, String> {
            match *self {}
        }
        pub fn prepare_checked(
            &self,
            _: &str,
            _: bool,
            _: bool,
            _: bool,
            _: IdentityCheck<'_>,
        ) -> Result<PreparedLaunch, String> {
            match *self {}
        }
        pub fn set_aside(&self, _: &str, _: Option<&str>) -> Result<bool, String> {
            match *self {}
        }
        pub fn bind(&self, _: &str, _: &str, _: u32) -> Result<bool, String> {
            match *self {}
        }
        pub fn boundary(&self, _: &str, _: &str, _: bool) -> Result<bool, String> {
            match *self {}
        }
        pub fn boundary_identity(&self, _: &str, _: &str, _: bool) -> Result<String, String> {
            match *self {}
        }
        pub fn take_replay(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            match *self {}
        }
        pub fn close(&self, _: &str, _: &str) -> Result<bool, String> {
            match *self {}
        }
    }
}

use bmux_application_resurrection_plugin_api::resurrection_host_v1::HostStatus;
use bmux_application_resurrection_plugin_api::resurrection_launch_v1::HostError;
use bmux_application_resurrection_plugin_api::resurrection_launch_v2::PreparedLaunch;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::{NativeLifecycleContext, PluginCommandError};
use declaration::provides::{
    resurrection_host_v1, resurrection_launch_v1, resurrection_launch_v2, resurrection_recovery_v1,
};

/// Statically bundleable, independently disableable host adapter.
#[derive(Default)]
pub struct ApplicationResurrectionPlugin {
    #[cfg(unix)]
    host: std::sync::RwLock<Option<host::Host>>,
}

impl Plugin for ApplicationResurrectionPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn resurrection_host_v1::v1::ResurrectionHostV1>()
            .provide::<dyn resurrection_launch_v1::v1::ResurrectionLaunchV1>()
            .provide::<dyn resurrection_launch_v2::v1::ResurrectionLaunchV2>()
            .provide::<dyn resurrection_recovery_v1::v1::ResurrectionRecoveryV1>();
    }

    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        std::future::ready(self.activate_host(cx.native()))
    }

    fn deactivate(
        &self,
        _cx: &mut Deactivation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        std::future::ready(self.deactivate_host())
    }
}

impl ApplicationResurrectionPlugin {
    // The resurrection host is Unix-only; elsewhere these keep the shared signature.
    #[cfg_attr(not(unix), allow(clippy::unused_self, clippy::unnecessary_wraps))]
    fn activate_host(&self, context: &NativeLifecycleContext) -> Result<(), PluginCommandError> {
        #[cfg(unix)]
        {
            let mut host = self
                .host
                .write()
                .map_err(|_| PluginCommandError::failed("resurrection host lock poisoned"))?;
            if host.is_some() {
                return Err(PluginCommandError::failed(
                    "resurrection host already active",
                ));
            }
            *host = Some(
                host::Host::with_runtime(
                    std::path::PathBuf::from(&context.connection.state_dir)
                        .join("application-resurrection"),
                    Some(std::path::Path::new(&context.connection.runtime_dir)),
                )
                .map_err(PluginCommandError::failed)?,
            );
        }
        #[cfg(not(unix))]
        let _ = context;
        Ok(())
    }

    // The resurrection host is Unix-only; elsewhere these keep the shared signature.
    #[cfg_attr(not(unix), allow(clippy::unused_self, clippy::unnecessary_wraps))]
    fn deactivate_host(&self) -> Result<(), PluginCommandError> {
        #[cfg(unix)]
        {
            let mut host = self
                .host
                .write()
                .map_err(|_| PluginCommandError::failed("resurrection host lock poisoned"))?;
            if let Some(active) = host.as_ref() {
                active.shutdown().map_err(PluginCommandError::failed)?;
            }
            *host = None;
        }
        Ok(())
    }

    /// Run one host operation against the active host. A cancelled call
    /// fails as a provider failure; an inactive host is the domain error
    /// `host unavailable`, and a host failure carries its message.
    // The resurrection host is Unix-only; elsewhere this keeps the shared signature.
    #[cfg_attr(not(unix), allow(clippy::unused_self))]
    fn with_host<T>(
        &self,
        cx: &Call,
        operation: impl FnOnce(&host::Host) -> Result<T, String>,
    ) -> author::Result<Result<T, HostError>> {
        Self::check_cancelled(cx)?;
        #[cfg(unix)]
        {
            let host = self
                .host
                .read()
                .map_err(|_| PluginCommandError::failed("resurrection host lock poisoned"))?;
            Ok(host
                .as_ref()
                .ok_or_else(|| HostError::Failed {
                    message: "host unavailable".into(),
                })
                .and_then(|host| operation(host).map_err(|message| HostError::Failed { message })))
        }
        #[cfg(not(unix))]
        {
            let _ = operation;
            Err(PluginCommandError::unavailable(
                "local transport unavailable",
            ))
        }
    }

    fn check_cancelled(cx: &Call) -> author::Result<()> {
        if cx
            .cancellation()
            .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
        {
            return Err(PluginCommandError::unavailable(
                "resurrection invocation cancelled",
            ));
        }
        Ok(())
    }
}

// Every body is a short, synchronous host-state step; none suspends.
impl resurrection_host_v1::v1::ResurrectionHostV1 for ApplicationResurrectionPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn status(&self, cx: &Call) -> author::Result<HostStatus> {
        Self::check_cancelled(cx)?;
        #[cfg(unix)]
        {
            let host = self
                .host
                .read()
                .map_err(|_| PluginCommandError::failed("resurrection host lock poisoned"))?;
            Ok(HostStatus {
                protocol: "application-resurrection/1".into(),
                available: host.is_some(),
                reason: None,
            })
        }
        #[cfg(not(unix))]
        Err(PluginCommandError::unavailable(
            "local transport unavailable",
        ))
    }
}

impl resurrection_launch_v1::v1::ResurrectionLaunchV1 for ApplicationResurrectionPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn prepare(
        &self,
        cx: &Call,
        key: String,
        restored: bool,
        shell: bool,
        replay: bool,
    ) -> author::Result<Result<String, HostError>> {
        self.with_host(cx, |host| host.prepare(&key, restored, shell, replay))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn bind(
        &self,
        cx: &Call,
        key: String,
        endpoint: String,
        pid: u32,
    ) -> author::Result<Result<bool, HostError>> {
        self.with_host(cx, |host| host.bind(&key, &endpoint, pid))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn boundary(
        &self,
        cx: &Call,
        key: String,
        endpoint: String,
        prompt: bool,
    ) -> author::Result<Result<bool, HostError>> {
        self.with_host(cx, |host| host.boundary(&key, &endpoint, prompt))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn close(
        &self,
        cx: &Call,
        key: String,
        endpoint: String,
    ) -> author::Result<Result<bool, HostError>> {
        self.with_host(cx, |host| host.close(&key, &endpoint))
    }
}

impl resurrection_launch_v2::v1::ResurrectionLaunchV2 for ApplicationResurrectionPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn take_replay(
        &self,
        cx: &Call,
        key: String,
        endpoint: String,
    ) -> author::Result<Result<Option<String>, HostError>> {
        self.with_host(cx, |host| host.take_replay(&key, &endpoint))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn boundary(
        &self,
        cx: &Call,
        key: String,
        endpoint: String,
        prompt: bool,
    ) -> author::Result<Result<String, HostError>> {
        self.with_host(cx, |host| host.boundary_identity(&key, &endpoint, prompt))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn prepare(
        &self,
        cx: &Call,
        key: String,
        restored: bool,
        shell: bool,
        replay: bool,
        expected_invocation: Option<String>,
    ) -> author::Result<Result<PreparedLaunch, HostError>> {
        self.with_host(cx, |host| {
            host.prepare_checked(
                &key,
                restored,
                shell,
                replay,
                host::IdentityCheck::Expected(expected_invocation.as_deref()),
            )
        })
    }
}

impl resurrection_recovery_v1::v1::ResurrectionRecoveryV1 for ApplicationResurrectionPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn set_aside(
        &self,
        cx: &Call,
        key: String,
        expected_invocation: Option<String>,
    ) -> author::Result<Result<bool, HostError>> {
        self.with_host(cx, |host| {
            host.set_aside(&key, expected_invocation.as_deref())
        })
    }
}

bmux_plugin_sdk::plugin!(ApplicationResurrectionPlugin);

#[cfg(all(test, unix))]
mod lifecycle_tests {
    use super::*;

    fn selected() -> author::DeclaredInstance<ApplicationResurrectionPlugin> {
        author::DeclaredInstance::new(
            ApplicationResurrectionPlugin::default(),
            declaration::PLUGIN_MANIFEST,
            declaration::SERVICE_CONTRACTS,
        )
        .unwrap()
    }

    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        plugin_definition()
            .validate()
            .expect("resurrection embedded identity must validate");
    }

    #[test]
    fn selected_instance_preserves_generated_contracts_for_checked_dispatch() {
        use bmux_plugin_sdk::definition::PluginInstance;

        let plugin = selected();
        for interface in [
            "resurrection-host-v1",
            "resurrection-launch-v1",
            "resurrection-launch-v2",
        ] {
            let generated = <bmux_application_resurrection_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface)
                .expect("declared interface must have generated evidence");
            let selected = plugin
                .service_contract_for(interface)
                .expect("selected implementation must expose generated evidence");
            assert_eq!(selected, generated);
            let checked =
                bmux_plugin_sdk::service_contract::encode(interface, generated, b"request")
                    .unwrap();
            assert_eq!(
                bmux_plugin_sdk::service_contract::decode_for(interface, selected, &checked)
                    .unwrap(),
                b"request"
            );
            assert!(
                bmux_plugin_sdk::service_contract::decode_for(
                    "unrelated-interface",
                    selected,
                    &checked,
                )
                .is_err()
            );
        }
        assert!(plugin.service_contract_for("unrelated-interface").is_none());
    }

    #[test]
    fn selected_prepare_decodes_one_checked_request_and_frames_one_response() {
        use bmux_plugin_sdk::definition::{PluginCallContext, PluginInstance};
        use bmux_plugin_sdk::{HostScope, ServiceKind, TypedServiceEndpoint};
        type Endpoint = bmux_application_resurrection_plugin_api::resurrection_launch_v2::client::PrepareEndpoint;

        let request: <Endpoint as TypedServiceEndpoint>::Request = serde_json::from_value(
            serde_json::json!({"key": "isolated-test", "restored": false, "shell": false,
                "replay": false, "expected_invocation": null}),
        )
        .unwrap();
        let body = bmux_plugin_sdk::encode_service_message(&request).unwrap();
        let evidence = <bmux_application_resurrection_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for("resurrection-launch-v2").unwrap();
        let checked =
            bmux_plugin_sdk::service_contract::encode("resurrection-launch-v2", evidence, &body)
                .unwrap();
        let context = bmux_plugin_sdk::NativeServiceContext {
            plugin_id: "bmux.application_resurrection".into(),
            request: bmux_plugin_sdk::ServiceRequest {
                caller_plugin_id: "example.caller".into(),
                service: bmux_plugin_sdk::RegisteredService {
                    capability: HostScope::new("bmux.application_resurrection.host").unwrap(),
                    kind: ServiceKind::Command,
                    interface_id: "resurrection-launch-v2".into(),
                    provider: bmux_plugin_sdk::ProviderId::Plugin(
                        "bmux.application_resurrection".into(),
                    ),
                },
                operation: "prepare".into(),
                payload: checked,
            },
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: [].into(),
            plugin_search_roots: [].into(),
            host: bmux_plugin_sdk::HostMetadata {
                product_name: "test".into(),
                product_version: "1".into(),
                plugin_api_version: bmux_plugin_sdk::CURRENT_PLUGIN_API_VERSION,
                plugin_abi_version: bmux_plugin_sdk::CURRENT_PLUGIN_ABI_VERSION,
            },
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: vec![],
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: std::collections::BTreeMap::default().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::new(),
            host_kernel_bridge: None,
            host_service_port: None,
        };
        let plugin = selected();
        let call = PluginCallContext {
            callback_execution: None,
            invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
            cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
            host_services: None,
        };
        let mut future = plugin.invoke(call, context);
        let std::task::Poll::Ready(result) = future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        else {
            panic!("inactive host prepare must settle without I/O")
        };
        let response = result.unwrap();
        assert!(response.error.is_none());
        let body = bmux_plugin_sdk::service_contract::decode_response(&response.payload).unwrap();
        assert!(bmux_plugin_sdk::service_contract::decode_response(body).is_err());
        let result: <Endpoint as TypedServiceEndpoint>::Response =
            bmux_plugin_sdk::decode_service_message(body).unwrap();
        assert!(
            matches!(result, Err(resurrection_launch_v1::HostError::Failed { message }) if message == "host unavailable")
        );
        assert!(plugin.plugin().host.read().unwrap().is_none());
    }

    #[test]
    fn fresh_instances_own_separate_host_slots() {
        let first = ApplicationResurrectionPlugin::default();
        let second = ApplicationResurrectionPlugin::default();
        assert!(first.host.read().unwrap().is_none());
        assert!(second.host.read().unwrap().is_none());
        first.deactivate_host().unwrap();
        second.deactivate_host().unwrap();
    }
}
