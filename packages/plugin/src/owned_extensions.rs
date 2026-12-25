//! A plugin's read of its own extension points, in both packaging modes.
//!
//! A host that adopts a plugin as the owner of its points
//! ([`ExtensionPoints::adopt_owner`]) offers each of its activations an
//! [`OwnedExtensions`] port through a trusted activation binder
//! ([`binder`]):
//!
//! - **In process** the port is an activation capability holding the host's
//!   points and the owner's id.
//! - **Dynamic** (a plug-rt library) the loader serves the same port as the
//!   plug-rt activation service [`OWNED_EXTENSIONS_SERVICE`] of the
//!   instance's scope; the plugin's copy of this crate builds a remote port
//!   naming that scope ([`OwnedExtensions::remote`]).
//!
//! Either way the port lists and invokes only the owner's own points: the
//! host checks ownership on every request ([`ExtensionPoints::owned`]).
//! Plugin code takes its port with [`take`].
use switchy_thread::sync::Arc;

use bmux_plugin_runtime::rt::services::{ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::PluginError;
use bmux_plugin_sdk::author::ExtensionPoint;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use serde::{Deserialize, Serialize};

use crate::ExtensionPoints;

/// The plug-rt activation service serving an owner's port to a dynamic
/// instance.
pub const OWNED_EXTENSIONS_SERVICE: &str = "bmux.owned-extensions";

fn failure(details: impl Into<String>) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.into(),
    }
}

/// One contribution to an owned point: its contributor and encoded data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contribution {
    pub plugin_id: String,
    pub data: Vec<u8>,
}

/// One decoded contribution to an owned point `E`.
#[derive(Debug, Clone)]
pub struct Contributed<E: ExtensionPoint> {
    pub plugin_id: String,
    pub data: E::Data,
}

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    List {
        point: String,
    },
    Invoke {
        point: String,
        plugin_id: String,
        payload: Vec<u8>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    List(Vec<Contribution>),
    Invoke(Vec<u8>),
}

#[derive(Clone)]
enum Route {
    Local {
        points: Arc<ExtensionPoints>,
        owner: String,
    },
    Remote {
        scope: u64,
    },
}

/// An activation's port to its plugin's own extension points.
#[derive(Clone)]
pub struct OwnedExtensions(Route);

impl std::fmt::Debug for OwnedExtensions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let route = match &self.0 {
            Route::Local { owner, .. } => format!("local({owner})"),
            Route::Remote { scope } => format!("remote({scope})"),
        };
        formatter
            .debug_tuple("OwnedExtensions")
            .field(&route)
            .finish()
    }
}

impl OwnedExtensions {
    /// The in-process port of `owner` to `points`.
    #[must_use]
    pub const fn local(points: Arc<ExtensionPoints>, owner: String) -> Self {
        Self(Route::Local { points, owner })
    }

    /// The port the host serves the activation of plug-rt instance scope
    /// `scope`, inside a dynamic plugin. `None` when this image is not a
    /// dynamic plugin or the host bound that activation no port.
    #[must_use]
    pub fn remote(scope: u64) -> Option<Self> {
        bmux_plugin_runtime::rt::services::scope_service_provided(scope, OWNED_EXTENSIONS_SERVICE)
            .then_some(Self(Route::Remote { scope }))
    }

    async fn request(&self, request: Request) -> bmux_plugin_sdk::Result<Reply> {
        match &self.0 {
            Route::Local { points, owner } => serve(points, owner, request).await,
            Route::Remote { scope } => request_remote(*scope, &request).await,
        }
    }

    /// The contributions to this plugin's own point `point`, in order.
    ///
    /// # Errors
    /// `point` is not this plugin's, or the host is unreachable.
    pub async fn list(&self, point: &str) -> bmux_plugin_sdk::Result<Vec<Contribution>> {
        match self
            .request(Request::List {
                point: point.to_owned(),
            })
            .await?
        {
            Reply::List(contributions) => Ok(contributions),
            Reply::Invoke(_) => Err(failure("owned extensions: unexpected reply")),
        }
    }

    /// Run one encoded behavior request against `plugin_id`'s contribution
    /// to this plugin's own point `point`.
    ///
    /// # Errors
    /// `point` is not this plugin's, `plugin_id` does not contribute to it,
    /// or its behavior failed.
    pub async fn invoke(
        &self,
        point: &str,
        plugin_id: &str,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        match self
            .request(Request::Invoke {
                point: point.to_owned(),
                plugin_id: plugin_id.to_owned(),
                payload,
            })
            .await?
        {
            Reply::Invoke(response) => Ok(response),
            Reply::List(_) => Err(failure("owned extensions: unexpected reply")),
        }
    }

    /// The decoded contributions to this plugin's own point `E`, in order.
    ///
    /// # Errors
    /// As [`Self::list`], or a contribution's data does not decode.
    pub async fn contributions<E: ExtensionPoint>(
        &self,
    ) -> bmux_plugin_sdk::Result<Vec<Contributed<E>>> {
        self.list(E::ID)
            .await?
            .into_iter()
            .map(|contribution| {
                Ok(Contributed {
                    data: bmux_plugin_sdk::decode_service_message(&contribution.data)?,
                    plugin_id: contribution.plugin_id,
                })
            })
            .collect()
    }

    /// Call `plugin_id`'s behavior for this plugin's own point `E` with one
    /// request of the point's generated `Request` type, decoding the
    /// response as `R`.
    ///
    /// # Errors
    /// As [`Self::invoke`], or the request or response does not encode.
    pub fn call<E: ExtensionPoint, R: serde::de::DeserializeOwned>(
        &self,
        plugin_id: &str,
        request: &impl Serialize,
    ) -> impl std::future::Future<Output = bmux_plugin_sdk::Result<R>> + Send + 'static {
        let payload = bmux_plugin_sdk::encode_service_message(request);
        let (port, plugin_id) = (self.clone(), plugin_id.to_owned());
        async move {
            let response = port.invoke(E::ID, &plugin_id, payload?).await?;
            bmux_plugin_sdk::decode_service_message(&response)
        }
    }
}

/// Answer one request of `owner` against `points`.
async fn serve(
    points: &ExtensionPoints,
    owner: &str,
    request: Request,
) -> bmux_plugin_sdk::Result<Reply> {
    match request {
        Request::List { point } => Ok(Reply::List(
            points
                .owned(owner, &point)?
                .into_iter()
                .map(|contribution| Contribution {
                    plugin_id: contribution.plugin_id,
                    data: contribution.data,
                })
                .collect(),
        )),
        Request::Invoke {
            point,
            plugin_id,
            payload,
        } => {
            let contribution = points
                .owned(owner, &point)?
                .into_iter()
                .find(|contribution| contribution.plugin_id == plugin_id)
                .ok_or_else(|| {
                    failure(format!(
                        "plugin '{plugin_id}' does not contribute to '{point}'"
                    ))
                })?;
            contribution
                .invoke(&point, payload)
                .await
                .map(Reply::Invoke)
        }
    }
}

async fn request_remote(scope: u64, request: &Request) -> bmux_plugin_sdk::Result<Reply> {
    use bmux_plugin_runtime::rt::services::StreamItem;
    let bytes = bmux_plugin_sdk::encode_service_message(request)?;
    let mut call = bmux_plugin_runtime::rt::services::open_scope_service(
        scope,
        OWNED_EXTENSIONS_SERVICE,
        &bytes,
        1,
    )
    .ok_or_else(|| failure("the host serves no owned extensions to this activation"))?;
    if let Some(refused) = call.refused() {
        return Err(failure(format!(
            "owned extensions refused by the host: {refused}"
        )));
    }
    match call.next().await {
        Ok(StreamItem::Terminal(outcome)) => {
            bmux_plugin_sdk::decode_service_message::<Result<Reply, String>>(&outcome)?
                .map_err(failure)
        }
        Ok(StreamItem::Event(_)) => Err(failure("owned extensions: unexpected event frame")),
        Err(refused) => Err(failure(format!(
            "owned extensions refused by the host: {refused}"
        ))),
    }
}

/// Serve one remote request of a dynamic activation on its local `port`.
pub(crate) fn serve_remote(port: &OwnedExtensions, request: &[u8]) -> ServiceOutcome {
    let port = port.clone();
    let request = bmux_plugin_sdk::decode_service_message::<Request>(request);
    Box::pin(async move {
        let result = match request {
            Ok(request) => port.request(request).await,
            Err(error) => Err(error),
        }
        .map_err(|error| error.to_string());
        bmux_plugin_sdk::encode_service_message(&result).unwrap_or_default()
    })
}

/// Host activation binder that offers each activation of `owner` its port to
/// `owner`'s own points in `points`.
#[must_use]
pub fn binder(points: Arc<ExtensionPoints>, owner: String) -> Arc<crate::ActivationBinder> {
    Arc::new(
        move |_scope: &bmux_plugin_runtime::ActivationScope,
              capabilities: &ActivationCapabilities| {
            capabilities
                .insert(OwnedExtensions::local(Arc::clone(&points), owner.clone()))
                .map_err(|error| failure(error.message))
        },
    )
}

/// Take the port to this plugin's own extension points the host supplied
/// to an activation: an activation capability in process, the plug-rt
/// activation service inside a dynamic plugin.
#[must_use]
pub fn take(capabilities: &ActivationCapabilities) -> Option<OwnedExtensions> {
    capabilities
        .take::<OwnedExtensions>()
        .ok()
        .or_else(|| OwnedExtensions::remote(bmux_plugin_runtime::rt::current_instance()))
}

/// Serve the port a host binder offered a dynamic activation, taking it out
/// of `capabilities`.
pub(crate) fn serve_dynamic(
    plug_rt: &bmux_plugin_runtime::rt::host::PlugRtHost,
    handle: u64,
    capabilities: &ActivationCapabilities,
) {
    if let Ok(port) = capabilities.take::<OwnedExtensions>() {
        plug_rt.bind_scope_services(
            handle,
            OWNED_EXTENSIONS_SERVICE,
            Arc::new(HostOwnedExtensions(port)),
        );
    }
}

struct HostOwnedExtensions(OwnedExtensions);

impl bmux_plugin_runtime::rt::services::ScopeServices for HostOwnedExtensions {
    fn provides(&self, name: &str) -> bool {
        name == OWNED_EXTENSIONS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, _events: StreamEvents) -> Option<ServiceOutcome> {
        (name == OWNED_EXTENSIONS_SERVICE).then(|| serve_remote(&self.0, &request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtensionInvoker;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::guest::Client;
    use bmux_plugin_runtime::rt::host::PlugRtHost;
    use bmux_plugin_runtime::rt::services::StreamItem;
    use bmux_plugin_sdk::definition::PluginFuture;

    /// Answers with the plugin's name and the request's length.
    struct Echo(&'static str);
    impl ExtensionInvoker for Echo {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let reply = format!("{}:{}", self.0, payload.len());
            Box::pin(async move { bmux_plugin_sdk::encode_service_message(&reply) })
        }
    }

    const POINT: &str = "own.plugin.participant/v1";

    fn points() -> Arc<ExtensionPoints> {
        let points = Arc::new(ExtensionPoints::new());
        points.adopt_owner("own.plugin");
        points
            .contribute("a.plugin", POINT, b"data", Arc::new(Echo("a")))
            .unwrap();
        points
    }

    #[switchy_async::test]
    async fn the_owner_lists_and_invokes_its_contributions_in_process() {
        let capabilities = ActivationCapabilities::default();
        let scope = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let activation = scope
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        binder(points(), "own.plugin".into())(&activation, &capabilities).unwrap();
        let port = take(&capabilities).unwrap();
        assert_eq!(
            port.list(POINT).await.unwrap(),
            [Contribution {
                plugin_id: "a.plugin".into(),
                data: b"data".to_vec()
            }]
        );
        let reply = port.invoke(POINT, "a.plugin", vec![1, 2]).await.unwrap();
        assert_eq!(
            bmux_plugin_sdk::decode_service_message::<String>(&reply).unwrap(),
            "a:2"
        );
        assert!(port.invoke(POINT, "b.plugin", Vec::new()).await.is_err());
        assert!(port.list("other.plugin.participant/v1").await.is_err());
        // Another plugin's port reads none of it.
        let other = OwnedExtensions::local(points(), "a.plugin".into());
        assert!(other.list(POINT).await.is_err());
    }

    /// The plug-rt boundary in process: the host serves the owner's port to
    /// that activation's scope only.
    #[switchy_async::test]
    async fn dynamic_owners_reach_their_points_over_plug_rt() {
        let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "own.plugin");
        let client: &'static Client =
            Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
        host.bind_scope(7, BackgroundTasks::new());
        host.bind_scope(8, BackgroundTasks::new());
        let capabilities = ActivationCapabilities::default();
        capabilities
            .insert(OwnedExtensions::local(points(), "own.plugin".into()))
            .unwrap();
        serve_dynamic(host, 7, &capabilities);
        assert!(capabilities.is_empty());
        assert!(client.scope_service_provided(7, OWNED_EXTENSIONS_SERVICE));
        assert!(!client.scope_service_provided(8, OWNED_EXTENSIONS_SERVICE));
        let request = bmux_plugin_sdk::encode_service_message(&Request::Invoke {
            point: POINT.into(),
            plugin_id: "a.plugin".into(),
            payload: vec![0; 3],
        })
        .unwrap();
        let mut call = client.scope_service_open(7, OWNED_EXTENSIONS_SERVICE, &request, 1);
        let StreamItem::Terminal(outcome) = call.next().await.unwrap() else {
            panic!("no events");
        };
        let Ok(Reply::Invoke(reply)) =
            bmux_plugin_sdk::decode_service_message::<Result<Reply, String>>(&outcome).unwrap()
        else {
            panic!("expected the behavior's reply");
        };
        assert_eq!(
            bmux_plugin_sdk::decode_service_message::<String>(&reply).unwrap(),
            "a:3"
        );
        host.unbind_scope(7);
        assert!(!client.scope_service_provided(7, OWNED_EXTENSIONS_SERVICE));
    }
}
