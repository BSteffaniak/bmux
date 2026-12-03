//! Remote roles live in the permissions plugin; connections sets them through
//! its typed BPDL commands.
use crate::trust::Role;
use bmux_error::{Result, ensure};
use bmux_permissions_plugin_api::remote_role_types::RemoteRole;
use bmux_permissions_plugin_api::{peer_role_commands, remote_role_commands, remote_role_state};
use bmux_plugin_sdk::TypedServiceClientError;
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

/// Grants through the permissions plugin, from inside a service or lifecycle call.
pub struct PermissionsGrants<'a, C: bmux_plugin::ServiceCaller + Sync + ?Sized> {
    pub caller: &'a C,
}

/// One generated permissions call's future, borrowing the dispatch client.
type Call<'c, T> = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::result::Result<T, TypedServiceClientError>> + 'c>,
>;

impl<C: bmux_plugin::ServiceCaller + Sync + ?Sized> PermissionsGrants<'_, C> {
    /// Complete one generated permissions call from this synchronous entry
    /// (the service dispatch it rides is synchronous).
    fn call<T>(
        &self,
        call: impl for<'c> FnOnce(
            &'c mut bmux_plugin::ServiceCallerDispatchClient<'_, C>,
        ) -> Call<'c, T>,
    ) -> Result<T> {
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new(self.caller);
        bmux_plugin::block_on_typed_dispatch(call(&mut client))
            .map_err(|error| bmux_error::err!("permissions plugin unavailable: {error}"))
    }
}

impl<C: bmux_plugin::ServiceCaller + Sync + ?Sized> RoleGrants for PermissionsGrants<'_, C> {
    fn set(&self, principal: Uuid, role: Role) -> Result<()> {
        let ack = self.call(|client| {
            Box::pin(remote_role_commands::client::set_remote_role(
                client,
                principal,
                to_api(role),
            ))
        })?;
        ensure!(ack.ok, "the permissions plugin refused the role");
        Ok(())
    }

    fn clear(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(|client| {
            Box::pin(remote_role_commands::client::clear_remote_role(
                client, principal,
            ))
        })?;
        ensure!(ack.ok, "the permissions plugin refused to clear the role");
        Ok(())
    }

    fn grant_peer(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(|client| {
            Box::pin(peer_role_commands::client::grant_peer_role(
                client, principal,
            ))
        })?;
        ensure!(ack.ok, "the permissions plugin refused the peer role");
        Ok(())
    }

    fn clear_peer(&self, principal: Uuid) -> Result<()> {
        let ack = self.call(|client| {
            Box::pin(peer_role_commands::client::clear_peer_role(
                client, principal,
            ))
        })?;
        ensure!(
            ack.ok,
            "the permissions plugin refused to clear the peer role"
        );
        Ok(())
    }

    fn get(&self, principal: Uuid) -> Result<Option<Role>> {
        self.call(|client| Box::pin(remote_role_state::client::remote_role(client, principal)))
            .map(|role| role.map(from_api))
    }
}

#[cfg(test)]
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
