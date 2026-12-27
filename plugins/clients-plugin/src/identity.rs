//! Local caller identity resolution. This is not federated authentication.

use bmux_clients_plugin_api::clients_identity::{IdentityError, LocalPrincipal, StreamProvenance};
use bmux_plugin::connection_principals::PrincipalPort;
use switchy_uuid::Uuid;

/// Foundational facade over the serialized host-bound kernel bridge. Missing or
/// old bridges fail closed; caller metadata is never used to choose an origin.
pub fn current_stream_provenance(
    caller: &impl bmux_plugin::ServiceCaller,
) -> Result<StreamProvenance, IdentityError> {
    match caller
        .execute_kernel_request(bmux_ipc::Request::CurrentStreamProvenance)
        .map_err(|_| IdentityError::UnsupportedContext)?
    {
        bmux_ipc::ResponsePayload::CurrentStreamProvenance { provenance } => Ok(match provenance {
            bmux_ipc::StreamProvenance::HostInternal => StreamProvenance::HostInternal,
            bmux_ipc::StreamProvenance::Local => StreamProvenance::Local,
            bmux_ipc::StreamProvenance::Admitted {
                subject_id,
                connection_id,
            } => StreamProvenance::Admitted {
                subject_id,
                connection_id,
            },
            bmux_ipc::StreamProvenance::Invalid => StreamProvenance::Invalid,
        }),
        _ => Err(IdentityError::UnsupportedContext),
    }
}

/// The principal of the host-attributed caller (`Call::caller_client_id`),
/// bound only at invocation entry, never from a registration-time fallback
/// connection, read through the host's principal port.
pub fn current_principal(
    principals: Option<&PrincipalPort>,
    caller_client_id: Option<Uuid>,
) -> Result<LocalPrincipal, IdentityError> {
    let caller = caller_client_id.ok_or(IdentityError::NoCurrentClient)?;
    let principals = principals.ok_or(IdentityError::UnsupportedContext)?;
    resolve_principal(principals, caller)
}

fn resolve_principal(
    principals: &PrincipalPort,
    caller: Uuid,
) -> Result<LocalPrincipal, IdentityError> {
    let principal_id = principals
        .principal(caller)
        .filter(|id| !id.is_nil())
        .ok_or(IdentityError::PrincipalUnavailable)?;
    Ok(LocalPrincipal { principal_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    /// The host's principal map, as a test edits it.
    #[derive(Clone, Default)]
    struct Principals(Arc<Mutex<BTreeMap<Uuid, Uuid>>>);

    impl Principals {
        fn set(&self, client: Uuid, principal: Uuid) {
            self.0.lock().unwrap().insert(client, principal);
        }

        fn remove(&self, client: Uuid) {
            self.0.lock().unwrap().remove(&client);
        }

        fn port(&self) -> PrincipalPort {
            let map = Arc::clone(&self.0);
            PrincipalPort::local(Arc::new(move |client| {
                map.lock().unwrap().get(&client).copied()
            }))
        }
    }

    fn identity_service_context(caller: Option<Uuid>) -> bmux_plugin_sdk::NativeServiceContext {
        use bmux_plugin_sdk::{
            ApiVersion, HostConnectionInfo, HostMetadata, HostScope, NativeServiceContext,
            ProviderId, RegisteredService, ServiceKind, ServiceRequest,
        };
        NativeServiceContext {
            host_service_port: None,
            plugin_id: "bmux.clients".into(),
            request: ServiceRequest {
                caller_plugin_id: "test.consumer".into(),
                service: RegisteredService {
                    capability: HostScope::new("bmux.clients.read").unwrap(),
                    kind: ServiceKind::Query,
                    interface_id: bmux_clients_plugin_api::clients_identity::INTERFACE_ID
                        .as_str()
                        .into(),
                    provider: ProviderId::Plugin("bmux.clients".into()),
                },
                operation: "current-principal".into(),
                payload: Vec::new(),
            },
            required_capabilities: [].into(),
            provided_capabilities: ["bmux.clients.read".into()].into(),
            services: [].into(),
            available_capabilities: ["bmux.clients.read".into()].into(),
            enabled_plugins: ["bmux.clients".into()].into(),
            plugin_search_roots: [].into(),
            host: HostMetadata {
                product_name: "bmux".into(),
                product_version: "test".into(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: caller,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    /// Serve `current-principal` through the generated dispatch, with the
    /// caller the host attributed to the invocation (checked frames, as a
    /// dylib or cross-process consumer sends them).
    async fn principal_for(
        plugin: &crate::ClientsPlugin,
        caller: Option<Uuid>,
    ) -> Result<LocalPrincipal, IdentityError> {
        use bmux_clients_plugin_api::clients_identity;
        use bmux_plugin_sdk::definition::PluginCallContext;

        let mut context = identity_service_context(caller);
        context.request.payload = bmux_plugin_sdk::service_contract::encode(
            clients_identity::INTERFACE_ID.as_str(),
            clients_identity::SERVICE_CONTRACT,
            &bmux_plugin_sdk::encode_service_message(&()).unwrap(),
        )
        .unwrap();
        let call = bmux_plugin_sdk::author::Call::from_service(
            PluginCallContext {
                callback_execution: None,
                invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
                host_services: None,
            },
            &context,
        );
        let response = clients_identity::v1::dispatch(plugin, call, context)
            .await
            .unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        bmux_plugin_sdk::decode_service_message(
            bmux_plugin_sdk::service_contract::decode_response(&response.payload).unwrap(),
        )
        .unwrap()
    }

    /// The generated provider answers for exactly the caller the host
    /// attributed to the invocation; nothing in the request chooses it.
    #[switchy_async::test]
    async fn generated_provider_resolves_only_the_host_attributed_caller() {
        let first = Uuid::from_u128(101);
        let second = Uuid::from_u128(102);
        let owner = Uuid::from_u128(103);
        let other_owner = Uuid::from_u128(104);
        let lookup = Principals::default();
        lookup.set(first, owner);
        lookup.set(second, other_owner);
        let plugin = crate::ClientsPlugin::with_principals(lookup.port());
        for (caller, expected) in [(first, owner), (second, other_owner)] {
            assert_eq!(
                principal_for(&plugin, Some(caller)).await,
                Ok(LocalPrincipal {
                    principal_id: expected
                }),
            );
        }
        assert_eq!(
            principal_for(&plugin, None).await,
            Err(IdentityError::NoCurrentClient)
        );
        lookup.remove(first);
        assert_eq!(
            principal_for(&plugin, Some(first)).await,
            Err(IdentityError::PrincipalUnavailable)
        );
    }

    /// Without host services the provenance query fails closed, as a
    /// missing kernel bridge does.
    #[switchy_async::test]
    async fn provenance_without_host_services_fails_closed() {
        use bmux_clients_plugin_api::clients_identity::v1::ClientsIdentity;
        let plugin = crate::ClientsPlugin::default();
        assert_eq!(
            plugin
                .current_stream_provenance(&bmux_plugin_sdk::author::Call::detached())
                .await
                .unwrap(),
            Err(IdentityError::UnsupportedContext)
        );
    }

    struct KernelCaller {
        provenance: Option<bmux_ipc::StreamProvenance>,
    }

    impl bmux_plugin::ServiceCaller for KernelCaller {
        fn call_service_raw(
            &self,
            _: &str,
            _: bmux_plugin_sdk::ServiceKind,
            _: &str,
            _: &str,
            _: Vec<u8>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            unreachable!("the foundational facade uses only the kernel bridge")
        }

        fn execute_kernel_request(
            &self,
            request: bmux_ipc::Request,
        ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
            assert_eq!(request, bmux_ipc::Request::CurrentStreamProvenance);
            let provenance = self.provenance.clone().ok_or(
                bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                    operation: "execute_kernel_request",
                },
            )?;
            Ok(bmux_ipc::ResponsePayload::CurrentStreamProvenance { provenance })
        }
    }

    #[test]
    fn provenance_facade_preserves_all_origins_and_denies_missing_bridge() {
        let subject_id = Uuid::from_u128(1);
        let connection_id = Uuid::from_u128(2);
        for (wire, expected) in [
            (bmux_ipc::StreamProvenance::Local, StreamProvenance::Local),
            (
                bmux_ipc::StreamProvenance::Admitted {
                    subject_id,
                    connection_id,
                },
                StreamProvenance::Admitted {
                    subject_id,
                    connection_id,
                },
            ),
            (
                bmux_ipc::StreamProvenance::Invalid,
                StreamProvenance::Invalid,
            ),
        ] {
            assert_eq!(
                current_stream_provenance(&KernelCaller {
                    provenance: Some(wire)
                }),
                Ok(expected)
            );
        }
        assert_eq!(
            current_stream_provenance(&KernelCaller { provenance: None }),
            Err(IdentityError::UnsupportedContext)
        );
    }

    #[test]
    fn generated_identity_contract_matches_manifest() {
        use bmux_clients_plugin_api::clients_identity;
        assert_eq!(
            clients_identity::INTERFACE_ID.as_str(),
            "clients-identity/v1"
        );
        assert!(
            crate::declaration::PLUGIN_MANIFEST.contains("interface_id = \"clients-identity/v1\"")
        );
        let value = LocalPrincipal {
            principal_id: Uuid::from_u128(7),
        };
        let encoded =
            bmux_plugin_sdk::encode_service_message(&Ok::<_, IdentityError>(value.clone()))
                .unwrap();
        let decoded: Result<LocalPrincipal, IdentityError> =
            bmux_plugin_sdk::decode_service_message(&encoded).unwrap();
        assert_eq!(decoded, Ok(value));
    }

    #[test]
    fn missing_caller_is_not_a_default_owner() {
        assert_eq!(
            current_principal(None, None),
            Err(IdentityError::NoCurrentClient)
        );
    }

    #[test]
    fn resolves_only_the_current_connection_and_rejects_disconnect() {
        let lookup = Principals::default();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let owner = Uuid::from_u128(3);
        let other_owner = Uuid::from_u128(4);
        lookup.set(first, owner);
        lookup.set(second, other_owner);
        assert_eq!(
            resolve_principal(&lookup.port(), first),
            Ok(LocalPrincipal {
                principal_id: owner
            })
        );
        assert_eq!(
            resolve_principal(&lookup.port(), second),
            Ok(LocalPrincipal {
                principal_id: other_owner
            })
        );
        lookup.remove(first);
        assert_eq!(
            resolve_principal(&lookup.port(), first),
            Err(IdentityError::PrincipalUnavailable)
        );
    }

    #[test]
    fn missing_and_nil_principals_are_not_durable_owners() {
        let caller = Uuid::from_u128(1);
        assert_eq!(
            resolve_principal(&Principals::default().port(), caller),
            Err(IdentityError::PrincipalUnavailable)
        );
        let lookup = Principals::default();
        lookup.set(caller, Uuid::nil());
        assert_eq!(
            resolve_principal(&lookup.port(), caller),
            Err(IdentityError::PrincipalUnavailable)
        );
    }
}
