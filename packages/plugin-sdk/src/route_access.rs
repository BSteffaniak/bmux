//! Route access classes for streams admitted from outside the host.
//!
//! Every service route declares a class in BPDL (`@access(...)` on an
//! interface, optionally overridden per operation). For a request on an
//! admitted stream the server looks up the route's class, checks that the
//! class is reachable remotely at all ([`remote_access_class`]), and asks the
//! plugins contributing to its `bmux.host.remote-access/v1` extension point
//! whether the stream's subject may use it. Local streams are never checked.
//!
//! A route with no class, or no contributed authorizer, is denied on
//! admitted streams, and [`RouteAccess::OwnerLocal`] is denied before any
//! authorizer is asked.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// What a route lets its caller do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteAccess {
    /// Read state and receive output.
    Observe,
    /// Change what runs or what is shown.
    Input,
    /// Change durable configuration of the runtime.
    Manage,
    /// Never reachable from an admitted stream.
    OwnerLocal,
}

impl RouteAccess {
    /// Every class, in BPDL spelling order.
    pub const ALL: [Self; 4] = [Self::Observe, Self::Input, Self::Manage, Self::OwnerLocal];

    /// The BPDL / manifest spelling (`observe`, `input`, `manage`, `owner-local`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Input => "input",
            Self::Manage => "manage",
            Self::OwnerLocal => "owner-local",
        }
    }
}

impl fmt::Display for RouteAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error parsing a [`RouteAccess`] spelling.
#[derive(Debug, Clone, PartialEq, Eq, switchy_error_derive::Error)]
#[error("unknown route access class `{0}` (expected observe, input, manage or owner-local)")]
pub struct ParseRouteAccessError(pub String);

impl FromStr for RouteAccess {
    type Err = ParseRouteAccessError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|access| access.as_str() == value)
            .ok_or_else(|| ParseRouteAccessError(value.to_string()))
    }
}

/// The class a request on an admitted stream asks an authorizer about:
/// `access` is the route's declared class (`None` when undeclared).
///
/// # Errors
/// The route declares no class, or is owner-local: no authorizer may grant
/// either.
pub fn remote_access_class(access: Option<RouteAccess>) -> Result<RouteAccess, RemoteAccessDenied> {
    let access = access.ok_or(RemoteAccessDenied::Undeclared)?;
    if access == RouteAccess::OwnerLocal {
        return Err(RemoteAccessDenied::OwnerLocal);
    }
    Ok(access)
}

/// Why a request on an admitted stream was denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, switchy_error_derive::Error)]
pub enum RemoteAccessDenied {
    /// The route declares no access class.
    #[error("route declares no access class and is not reachable remotely")]
    Undeclared,
    /// The route is owner-local.
    #[error("route is owner-local and not reachable remotely")]
    OwnerLocal,
    /// No plugin authorizes remote access.
    #[error("no remote access authorizer is contributed")]
    NoAuthorizer,
    /// The authorizer refused this class for the subject.
    #[error("remote principal is not granted `{0}` access")]
    NotGranted(RouteAccess),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spelling_round_trips() {
        for access in RouteAccess::ALL {
            assert_eq!(access.as_str().parse::<RouteAccess>().unwrap(), access);
            assert_eq!(
                serde_json::to_string(&access).unwrap(),
                format!("\"{}\"", access.as_str())
            );
        }
        assert!("owner_local".parse::<RouteAccess>().is_err());
    }

    #[test]
    fn undeclared_and_owner_local_routes_are_never_asked_about() {
        assert_eq!(
            remote_access_class(None),
            Err(RemoteAccessDenied::Undeclared)
        );
        assert_eq!(
            remote_access_class(Some(RouteAccess::OwnerLocal)),
            Err(RemoteAccessDenied::OwnerLocal)
        );
        for access in [
            RouteAccess::Observe,
            RouteAccess::Input,
            RouteAccess::Manage,
        ] {
            assert_eq!(remote_access_class(Some(access)), Ok(access));
        }
    }
}
