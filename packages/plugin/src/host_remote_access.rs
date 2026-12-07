//! Who may use routes from streams admitted from outside the host, in both
//! packaging modes.
//!
//! A host declares the `bmux.host.remote-access/v1` extension point
//! ([`declare`]) and asks it for every request on an admitted stream
//! ([`RemoteAccess::authorize`]). The route's own access class is checked
//! first ([`bmux_plugin_sdk::remote_access_class`]): an undeclared or
//! owner-local route is refused before any contribution is asked. Access is
//! then granted only when at least one plugin contributes and every
//! contribution allows it. Each answer is the contributor's behavior, called
//! through its instance's extension port, in process or across a dynamic
//! library's boundary. Nothing here knows who grants what.
use bmux_plugin_sdk::host_points::extension_points::remote_access_v1 as point;
use bmux_plugin_sdk::host_points::host_remote_access_types::RouteAccess as WireAccess;
use bmux_plugin_sdk::{RemoteAccessDenied, RouteAccess};
use switchy_uuid::Uuid;

use crate::{ExtensionPoints, ExtensionSet};

/// Offer the remote access extension point.
///
/// # Errors
/// It is already declared.
pub fn declare(points: &ExtensionPoints) -> bmux_plugin_sdk::Result<()> {
    points.declare::<point::Point>()
}

/// The wire form of a route access class.
#[must_use]
pub const fn wire_access(access: RouteAccess) -> WireAccess {
    match access {
        RouteAccess::Observe => WireAccess::Observe,
        RouteAccess::Input => WireAccess::Input,
        RouteAccess::Manage => WireAccess::Manage,
        RouteAccess::OwnerLocal => WireAccess::OwnerLocal,
    }
}

/// A route access class from its wire form.
#[must_use]
pub const fn route_access(access: WireAccess) -> RouteAccess {
    match access {
        WireAccess::Observe => RouteAccess::Observe,
        WireAccess::Input => RouteAccess::Input,
        WireAccess::Manage => RouteAccess::Manage,
        WireAccess::OwnerLocal => RouteAccess::OwnerLocal,
    }
}

/// A host's authorizers: the contributions to the remote access point.
pub struct RemoteAccess {
    set: ExtensionSet<point::Point>,
}

impl RemoteAccess {
    /// The authorizers contributing to the point declared in `points`.
    ///
    /// # Errors
    /// The point is not declared.
    pub fn new(points: &ExtensionPoints) -> bmux_plugin_sdk::Result<Self> {
        Ok(Self {
            set: points.set::<point::Point>()?,
        })
    }

    /// Whether `subject` may use a route of class `access` (`None` when the
    /// route declares none).
    ///
    /// # Errors
    /// Why the request is refused: the route is not reachable remotely, no
    /// plugin authorizes remote access, an authorizer refused, or one could
    /// not answer (refused, never granted).
    pub async fn authorize(
        &self,
        subject: Uuid,
        access: Option<RouteAccess>,
    ) -> Result<(), RemoteAccessDenied> {
        let access = bmux_plugin_sdk::remote_access_class(access)?;
        let authorizers = self
            .set
            .snapshot()
            .map_err(|_| RemoteAccessDenied::NoAuthorizer)?;
        if authorizers.is_empty() {
            return Err(RemoteAccessDenied::NoAuthorizer);
        }
        let request = point::Request::Authorize {
            subject,
            access: wire_access(access),
        };
        for authorizer in authorizers {
            if !authorizer.call::<bool>(&request).await.unwrap_or(false) {
                return Err(RemoteAccessDenied::NotGranted(access));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtensionInvoker;
    use bmux_plugin_sdk::definition::PluginFuture;

    /// Grants exactly the classes it holds.
    struct Grants(Vec<WireAccess>);
    impl ExtensionInvoker for Grants {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let point::Request::Authorize { access, .. } =
                bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            let allowed = self.0.contains(&access);
            Box::pin(async move { bmux_plugin_sdk::encode_service_message(&allowed) })
        }
    }

    fn contribute(points: &ExtensionPoints, id: &str, grants: Vec<WireAccess>) {
        points
            .contribute(
                id,
                <point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(&point::Data { id: id.into() }).unwrap(),
                std::sync::Arc::new(Grants(grants)),
            )
            .unwrap();
    }

    #[switchy_async::test]
    async fn every_authorizer_must_allow_and_none_denies_everything() {
        let points = ExtensionPoints::new();
        declare(&points).unwrap();
        let access = RemoteAccess::new(&points).unwrap();
        let subject = Uuid::from_u128(1);
        assert_eq!(
            access.authorize(subject, Some(RouteAccess::Observe)).await,
            Err(RemoteAccessDenied::NoAuthorizer)
        );
        contribute(
            &points,
            "a.roles",
            vec![WireAccess::Observe, WireAccess::Input],
        );
        assert_eq!(
            access.authorize(subject, Some(RouteAccess::Input)).await,
            Ok(())
        );
        assert_eq!(
            access.authorize(subject, None).await,
            Err(RemoteAccessDenied::Undeclared)
        );
        assert_eq!(
            access
                .authorize(subject, Some(RouteAccess::OwnerLocal))
                .await,
            Err(RemoteAccessDenied::OwnerLocal)
        );
        contribute(&points, "b.roles", vec![WireAccess::Observe]);
        assert_eq!(
            access.authorize(subject, Some(RouteAccess::Input)).await,
            Err(RemoteAccessDenied::NotGranted(RouteAccess::Input))
        );
        assert_eq!(
            access.authorize(subject, Some(RouteAccess::Observe)).await,
            Ok(())
        );
    }
}
