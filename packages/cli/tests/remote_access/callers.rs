//! Who a call is from, as what answers it sees it: a person, or a plugin of this or another
//! machine. The requests are those that a client's host sends, with the name it gives a plugin.

use bmux_client::{BmuxClient, TransportConnector as _};
use bmux_connections_plugin_api::connection_types::{ServiceInvocation, ServiceInvokeKind};
use bmux_connections_plugin_api::connections_commands;
use bmux_connections_plugin_api::hosting_commands::client as hosting;
use bmux_connections_plugin_api::hosting_types::DeviceRole;
use bmux_connections_plugin_api::peer_trust_commands::client as peer_trust;
use bmux_connections_plugin_client::connector::SavedHostConnector;
use bmux_ipc::{InvokeServiceKind, Request, Response, ResponsePayload};
use bmux_marketplace_plugin_api::marketplace_state::client as marketplace;
use bmux_marketplace_plugin_api::marketplace_types::MarketplaceError;
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::HostIo;
use bmux_plugin_sdk::{TypedDispatchClient, TypedDispatchClientError, TypedDispatchClientResult};

use super::harness::{Host, RemoteSettings, Role, pair_only, reserve_udp_port};
use super::{ALIAS, paired};
use crate::support::HANG_GUARD;

/// An installed plugin.
const INSTALLED: &str = "example.installed";

fn runtime() -> switchy_async::runtime::Runtime {
    switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

/// A client whose calls are `caller`'s, a person's without one.
struct Calls<'a> {
    client: &'a mut BmuxClient,
    caller: Option<&'a str>,
}

impl TypedDispatchClient for Calls<'_> {
    fn requires_service_contracts(&self) -> bool {
        self.client.requires_service_contracts()
    }

    async fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> TypedDispatchClientResult<Vec<u8>> {
        let (capability, interface_id) = (capability.to_owned(), interface_id.to_owned());
        let operation = operation.to_owned();
        let request = match self.caller {
            Some(caller) => Request::InvokeServiceAsPlugin {
                caller_plugin_id: caller.to_owned(),
                capability,
                kind,
                interface_id: interface_id.clone(),
                operation: operation.clone(),
                payload,
            },
            None => Request::InvokeService {
                capability,
                kind,
                interface_id: interface_id.clone(),
                operation: operation.clone(),
                payload,
            },
        };
        let answer = switchy_async::time::timeout(HANG_GUARD, self.client.request_raw(request))
            .await
            .expect("an answer in time");
        match answer {
            Ok(Response::Ok(ResponsePayload::ServiceInvoked { payload })) => Ok(payload),
            other => Err(TypedDispatchClientError::unexpected_response(
                interface_id,
                operation,
                format!("{other:?}"),
            )),
        }
    }
}

/// Calls that the connections plugin of the server makes for its caller, at `target`.
struct Through<'a> {
    calls: Calls<'a>,
    target: &'a str,
}

impl TypedDispatchClient for Through<'_> {
    fn requires_service_contracts(&self) -> bool {
        true
    }

    async fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> TypedDispatchClientResult<Vec<u8>> {
        let invocation = ServiceInvocation {
            target: self.target.to_owned(),
            capability: capability.to_owned(),
            kind: match kind {
                InvokeServiceKind::Query => ServiceInvokeKind::InvokeQuery,
                InvokeServiceKind::Command => ServiceInvokeKind::InvokeCommand,
            },
            interface_id: interface_id.to_owned(),
            operation: operation.to_owned(),
            payload,
            options: None,
        };
        connections_commands::client::invoke_service(&mut self.calls, invocation)
            .await
            .expect("the connections plugin answers")
            .map_err(|error| {
                TypedDispatchClientError::unexpected_response(
                    interface_id,
                    operation,
                    format!("{error:?}"),
                )
            })
    }
}

/// Dialing a host is granted to the program that does it, as bmux's command line is.
fn dialing() -> BackgroundTasks {
    BackgroundTasks::new().with_host_io([HostIo::Quic, HostIo::TcpConnect].iter().collect())
}

/// The marketplace of a machine is for the people who may manage it. A plugin of a machine they
/// connect from is none of them, whatever name it has there.
#[test]
fn a_plugin_of_another_machine_is_not_taken_for_a_person() {
    let fixture = paired("callers", Role::Full);
    runtime().block_on(async {
        let connector = SavedHostConnector::new(fixture.client.paths());
        let client = connector.connect(ALIAS, "remote-callers-test");
        let mut client = dialing()
            .scoped(client)
            .await
            .expect("connect to the paired host");
        // The person, also through the marketplace's own screen.
        for person in [None, Some("bmux.marketplace")] {
            let mut calls = Calls {
                client: &mut client,
                caller: person,
            };
            let answer = marketplace::machine(&mut calls).await.expect("answers");
            assert!(answer.is_ok(), "{person:?}: {answer:?}");
        }
        for plugin in [
            INSTALLED,
            "bmux.command_palette",
            "bmux.core",
            "bmux.marketplace@remote",
            "",
        ] {
            let mut calls = Calls {
                client: &mut client,
                caller: Some(plugin),
            };
            let answer = marketplace::machine(&mut calls).await.expect("answers");
            assert!(
                matches!(answer, Err(MarketplaceError::NotAllowed)),
                "{plugin:?}: {answer:?}"
            );
        }
    });
}

/// The connections plugin calls other machines, and this one, for whom asks it: they learn who
/// that is.
#[test]
fn a_plugin_is_not_taken_for_a_person_through_the_connections() {
    let there = Host::start(
        "through-t",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let here = Host::start(
        "through-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    pair_only(&there, &here, ALIAS, "here", Role::Full);
    runtime().block_on(async {
        let mut client = BmuxClient::connect(&here.env.endpoint(), HANG_GUARD, "through-test")
            .await
            .expect("connect");
        for target in ["local", ALIAS] {
            for (caller, may) in [(None, true), (Some(INSTALLED), false)] {
                let mut calls = Through {
                    calls: Calls {
                        client: &mut client,
                        caller,
                    },
                    target,
                };
                let answer = marketplace::machine(&mut calls).await.expect("answers");
                assert_eq!(answer.is_ok(), may, "{caller:?} at {target}: {answer:?}");
            }
        }
    });
}

/// Which devices a machine trusts is for its owner, and for the cluster, which vouches for the
/// devices of its members.
#[test]
fn a_plugin_cannot_admit_or_revoke_devices() {
    let host = Host::start("trust", RemoteSettings::loopback_host(reserve_udp_port()));
    runtime().block_on(async {
        let mut client = BmuxClient::connect(&host.env.endpoint(), HANG_GUARD, "trust-test")
            .await
            .expect("connect");
        for (caller, may) in [
            (None, true),
            (Some("bmux.cluster"), true),
            (Some(INSTALLED), false),
            (Some("bmux.command_palette"), false),
        ] {
            let key = iroh::SecretKey::generate().public().to_string();
            let mut calls = Calls {
                client: &mut client,
                caller,
            };
            let admitted = peer_trust::admit_device(&mut calls, key.clone(), "other".into()).await;
            assert_eq!(admitted.is_ok(), may, "{caller:?} admits: {admitted:?}");
            if !may {
                // Nothing was admitted: the owner's is the first.
                calls.caller = None;
                let admitted =
                    peer_trust::admit_device(&mut calls, key.clone(), "other".into()).await;
                assert!(admitted.expect("the owner admits").created, "{caller:?}");
                calls.caller = caller;
            }
            let revoked = peer_trust::revoke_device_key(&mut calls, key).await;
            assert_eq!(revoked.is_ok(), may, "{caller:?} revokes: {revoked:?}");
            // Nor by way of pairing: whoever begins it can also approve it.
            let begun = hosting::begin_pairing(&mut calls, DeviceRole::Full, None, 60).await;
            assert_eq!(begun.is_ok(), may, "{caller:?} pairs: {begun:?}");
            if let Ok(begun) = begun {
                let ended = hosting::end_pairing(&mut calls, begun.session_id).await;
                assert!(ended.expect("ends"), "{caller:?}");
            }
        }
    });
}
