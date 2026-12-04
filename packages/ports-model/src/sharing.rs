//! Which paired devices may reach an endpoint.
//!
//! The machine an app runs on always reaches it. Other devices reach it only
//! when its [`Sharing`] covers their role, so sharing is decided per endpoint
//! and per device, never per connection: revoking or demoting a device takes
//! effect on its next stream.
use serde::{Deserialize, Serialize};

/// The role a paired device holds on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceRole {
    /// Observes, types and changes the runtime; acts as the host user.
    Full,
    /// Observes only.
    ViewOnly,
}

/// Who besides the machine itself may reach an endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sharing {
    /// Only the machine the app runs on.
    Local,
    /// Paired devices with the full role. They can already run commands as
    /// the host user, so reaching the user's apps gives them nothing new.
    #[default]
    FullDevices,
    /// Every paired device, view-only ones included.
    AllDevices,
}

impl Sharing {
    /// Whether a paired device with `role` may reach the endpoint.
    #[must_use]
    pub const fn admits(self, role: DeviceRole) -> bool {
        match self {
            Self::Local => false,
            Self::FullDevices => matches!(role, DeviceRole::Full),
            Self::AllDevices => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_admits_roles_it_covers() {
        assert!(!Sharing::Local.admits(DeviceRole::Full));
        assert!(!Sharing::Local.admits(DeviceRole::ViewOnly));
        assert!(Sharing::FullDevices.admits(DeviceRole::Full));
        assert!(!Sharing::FullDevices.admits(DeviceRole::ViewOnly));
        assert!(Sharing::AllDevices.admits(DeviceRole::Full));
        assert!(Sharing::AllDevices.admits(DeviceRole::ViewOnly));
        assert_eq!(Sharing::default(), Sharing::FullDevices);
    }
}
