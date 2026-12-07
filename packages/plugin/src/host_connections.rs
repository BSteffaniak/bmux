//! Plugins' work at the edges of a host's client connections, in both
//! packaging modes.
//!
//! A host declares the `bmux.host.connections/v1` extension point
//! ([`declare`]). Once a connection's handshake binds it to a principal the
//! host awaits [`Connections::connected`] before serving its first request,
//! and when the connection ends it awaits [`Connections::disconnected`].
//! Each runs the contributions that asked for it, one after another in
//! plugin order, through each instance's extension port, in process or
//! across a dynamic library's boundary. A failure is logged and does not
//! stop the others. Nothing here knows what any contribution does.
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as point;
use switchy_uuid::Uuid;

use crate::{Extension, ExtensionPoints, ExtensionSet};

/// Offer the connections extension point.
///
/// # Errors
/// It is already declared.
pub fn declare(points: &ExtensionPoints) -> bmux_plugin_sdk::Result<()> {
    points.declare::<point::Point>()
}

/// A host's connection participants: the contributions to the point.
pub struct Connections {
    set: ExtensionSet<point::Point>,
}

impl Connections {
    /// The participants contributing to the point declared in `points`.
    ///
    /// # Errors
    /// The point is not declared.
    pub fn new(points: &ExtensionPoints) -> bmux_plugin_sdk::Result<Self> {
        Ok(Self {
            set: points.set::<point::Point>()?,
        })
    }

    fn participants(&self, wanted: impl Fn(&point::Data) -> bool) -> Vec<Extension<point::Point>> {
        match self.set.snapshot() {
            Ok(extensions) => extensions
                .into_iter()
                .filter(|extension| wanted(&extension.data))
                .collect(),
            Err(error) => {
                switchy_log::warn!(%error, "connection participants unavailable");
                Vec::new()
            }
        }
    }

    async fn run(&self, wanted: impl Fn(&point::Data) -> bool, request: point::Request) {
        for participant in self.participants(wanted) {
            if let Err(error) = participant.call::<()>(&request).await {
                switchy_log::warn!(
                    plugin_id = participant.plugin_id.as_str(),
                    %error,
                    "connection participant failed"
                );
            }
        }
    }

    /// `client` connected, bound to `principal`.
    pub async fn connected(&self, client: Uuid, principal: Uuid) {
        self.run(
            |data| data.connected,
            point::Request::Connected { client, principal },
        )
        .await;
    }

    /// `client`'s connection ended.
    pub async fn disconnected(&self, client: Uuid) {
        self.run(
            |data| data.disconnected,
            point::Request::Disconnected { client },
        )
        .await;
    }

    /// Whether any participant that records attachments says `client`
    /// shows an attach stream. A participant that cannot answer says no.
    pub async fn attached(&self, client: Uuid) -> bool {
        let request = point::Request::Attached { client };
        for participant in self.participants(|data| data.attachments) {
            if participant.call::<bool>(&request).await.unwrap_or(false) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtensionInvoker;
    use bmux_plugin_sdk::definition::PluginFuture;
    use std::sync::{Arc, Mutex};

    /// Records the requests it receives; says `attached` for client 1.
    struct Recorder(&'static str, Arc<Mutex<Vec<String>>>);
    impl ExtensionInvoker for Recorder {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let request: point::Request =
                bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            self.1
                .lock()
                .unwrap()
                .push(format!("{}:{request:?}", self.0));
            let reply = match request {
                point::Request::Attached { client } => {
                    bmux_plugin_sdk::encode_service_message(&(client == Uuid::from_u128(1)))
                }
                _ => bmux_plugin_sdk::encode_service_message(&()),
            };
            Box::pin(async move { reply })
        }
    }

    fn contribute(
        points: &ExtensionPoints,
        plugin: &'static str,
        data: &point::Data,
        calls: &Arc<Mutex<Vec<String>>>,
    ) {
        points
            .contribute(
                plugin,
                <point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(data).unwrap(),
                Arc::new(Recorder(plugin, Arc::clone(calls))),
            )
            .unwrap();
    }

    #[switchy_async::test]
    async fn each_edge_reaches_the_participants_that_asked_for_it() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let points = ExtensionPoints::new();
        declare(&points).unwrap();
        let connections = Connections::new(&points).unwrap();
        contribute(
            &points,
            "a.both",
            &point::Data {
                connected: true,
                disconnected: true,
                attachments: true,
            },
            &calls,
        );
        contribute(
            &points,
            "b.gone",
            &point::Data {
                connected: false,
                disconnected: true,
                attachments: false,
            },
            &calls,
        );
        let (client, principal) = (Uuid::from_u128(1), Uuid::from_u128(2));
        connections.connected(client, principal).await;
        connections.disconnected(client).await;
        assert!(connections.attached(client).await);
        assert!(!connections.attached(principal).await);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                format!("a.both:Connected {{ client: {client}, principal: {principal} }}"),
                format!("a.both:Disconnected {{ client: {client} }}"),
                format!("b.gone:Disconnected {{ client: {client} }}"),
                format!("a.both:Attached {{ client: {client} }}"),
                format!("a.both:Attached {{ client: {principal} }}"),
            ]
        );
    }
}
