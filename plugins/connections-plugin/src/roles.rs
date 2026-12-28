//! Remote roles live in the permissions plugin; connections sets them through
//! its typed BPDL commands.
use crate::trust::Role;
use bmux_error::{Result, ensure};
use bmux_permissions_plugin_api::remote_role_types::RemoteRole;
use bmux_permissions_plugin_api::{peer_role_commands, remote_role_commands, remote_role_state};
use bmux_plugin_sdk::{PluginCommandError, PluginHostServices};
use switchy_uuid::Uuid;

/// The grant side of the approval transition.
pub trait RoleGrants {
    fn set(&self, principal: Uuid, role: Role) -> Result<()>;
    fn clear(&self, principal: Uuid) -> Result<()>;
    fn get(&self, principal: Uuid) -> Result<Option<Role>>;
    /// The full role for a peer another local authority vouches for; leaves
    /// a role the owner set as it is.
    fn grant_peer(&self, principal: Uuid) -> Result<()>;
    /// Remove a peer grant; leaves a role the owner set as it is.
    fn clear_peer(&self, principal: Uuid) -> Result<()>;
}

const fn to_api(role: Role) -> RemoteRole {
    match role {
        Role::Full => RemoteRole::Full,
        Role::ViewOnly => RemoteRole::ViewOnly,
    }
}

const fn from_api(role: RemoteRole) -> Role {
    match role {
        RemoteRole::Full => Role::Full,
        RemoteRole::ViewOnly => Role::ViewOnly,
    }
}

/// Grants through the permissions plugin's generated clients, with the host
/// services of the call or activation they serve.
///
/// [`RoleGrants`] is synchronous (the trust store's transitions take it
/// inside their transaction), so each call waits for its async client call on
/// the host runtime: only from the blocking pool, never a runtime worker.
pub struct PermissionsGrants {
    host: Option<PluginHostServices>,
}

impl PermissionsGrants {
    #[must_use]
    pub const fn new(host: Option<PluginHostServices>) -> Self {
        Self { host }
    }

    fn call<T, F>(&self, call: impl FnOnce(PluginHostServices) -> F) -> Result<T>
    where
        F: std::future::Future<Output = std::result::Result<T, PluginCommandError>>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let host = self
            .host
            .clone()
            .ok_or_else(|| bmux_error::err!("permissions plugin unavailable: no host services"))?;
        crate::host::wait(call(host))?
            .map_err(|error| bmux_error::err!("permissions plugin unavailable: {error}"))
    }
}

impl RoleGrants for PermissionsGrants {
    fn set(&self, principal: Uuid, role: Role) -> Result<()> {
        let ack = self.call(move |host| async move {
            remote_role_commands::v1::Client::remote(host)
                .set_remote_role(principal, to_api(role))
                .await
        })?;
        ensure!(ack.ok, "the permissions plugin refused the role");
        Ok(())
    }

    fn clear(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(move |host| async move {
            remote_role_commands::v1::Client::remote(host)
                .clear_remote_role(principal)
                .await
        })?;
        ensure!(ack.ok, "the permissions plugin refused to clear the role");
        Ok(())
    }

    fn grant_peer(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(move |host| async move {
            peer_role_commands::v1::Client::remote(host)
                .grant_peer_role(principal)
                .await
        })?;
        ensure!(ack.ok, "the permissions plugin refused the peer role");
        Ok(())
    }

    fn clear_peer(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(move |host| async move {
            peer_role_commands::v1::Client::remote(host)
                .clear_peer_role(principal)
                .await
        })?;
        ensure!(
            ack.ok,
            "the permissions plugin refused to clear the peer role"
        );
        Ok(())
    }

    fn get(&self, principal: Uuid) -> Result<Option<Role>> {
        self.call(move |host| async move {
            remote_role_state::v1::Client::remote(host)
                .remote_role(principal)
                .await
        })
        .map(|role| role.map(from_api))
    }
}

#[cfg(all(test, not(feature = "simulator")))]
pub mod memory {
    use super::{Role, RoleGrants};
    use bmux_error::{Result, bail};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use switchy_uuid::Uuid;

    /// In-memory grants for tests; `fail` makes `set` fail.
    #[derive(Default)]
    pub struct MemoryGrants {
        pub roles: Mutex<BTreeMap<Uuid, Role>>,
        pub fail: std::sync::atomic::AtomicBool,
    }

    impl RoleGrants for MemoryGrants {
        fn set(&self, principal: Uuid, role: Role) -> Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                bail!("injected grant failure");
            }
            self.roles.lock().unwrap().insert(principal, role);
            Ok(())
        }
        fn clear(&self, principal: Uuid) -> Result<()> {
            self.roles.lock().unwrap().remove(&principal);
            Ok(())
        }
        fn get(&self, principal: Uuid) -> Result<Option<Role>> {
            Ok(self.roles.lock().unwrap().get(&principal).copied())
        }
        fn grant_peer(&self, principal: Uuid) -> Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                bail!("injected grant failure");
            }
            self.roles
                .lock()
                .unwrap()
                .entry(principal)
                .or_insert(Role::Full);
            Ok(())
        }
        fn clear_peer(&self, principal: Uuid) -> Result<()> {
            self.roles.lock().unwrap().remove(&principal);
            Ok(())
        }
    }
}
