//! The permissions plugin's remote access contract, run in both packaging
//! modes by `TestHost`: the host asks its contribution to the host's remote
//! access point about remote principals, and the answers follow the roles
//! the owner sets through its typed commands.

use bmux_permissions_plugin_api::remote_role_types::RemoteRole;
use bmux_permissions_plugin_api::{remote_rights, remote_role_commands, remote_role_state};
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::host_points::extension_points::remote_access_v1 as remote_access;
use bmux_plugin_sdk::host_points::host_remote_access_types::RouteAccess;
use bmux_plugin_test::{Mode, TestHost};
use switchy_uuid::Uuid;

const SUBJECT: Uuid = Uuid::from_u128(0x5EB);

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .extension_point::<remote_access::Point>()?
        .load(bmux_permissions_plugin::plugin_crate())
        .await?;
    let authorizers = host.extensions::<remote_access::Point>()?.snapshot()?;
    let [authorizer] = authorizers.as_slice() else {
        panic!("permissions contributes one authorizer");
    };
    let ask = |access| async move {
        let request = remote_access::Request::Authorize {
            subject: SUBJECT,
            access,
        };
        authorizer.call::<bool>(&request).await
    };

    // An unknown principal gets nothing.
    assert!(!ask(RouteAccess::Observe).await?);

    // The owner's view-only role lets it observe, and nothing more.
    host.remote::<remote_role_commands::v1::Client>()
        .set_remote_role(SUBJECT, RemoteRole::ViewOnly)
        .await?;
    assert_eq!(
        host.remote::<remote_role_state::v1::Client>()
            .remote_role(SUBJECT)
            .await?,
        Some(RemoteRole::ViewOnly)
    );
    assert!(ask(RouteAccess::Observe).await?);
    assert!(!ask(RouteAccess::Input).await?);
    let rights = host.remote::<remote_rights::v1::Client>();
    assert!(!rights.may_run_commands(SUBJECT).await?);

    // Full allows every remote class; owner-local stays the owner's.
    host.remote::<remote_role_commands::v1::Client>()
        .set_remote_role(SUBJECT, RemoteRole::Full)
        .await?;
    assert!(ask(RouteAccess::Manage).await?);
    assert!(!ask(RouteAccess::OwnerLocal).await?);
    assert!(rights.may_run_commands(SUBJECT).await?);

    // Clearing the role withdraws it.
    host.remote::<remote_role_commands::v1::Client>()
        .clear_remote_role(SUBJECT)
        .await?;
    assert!(!ask(RouteAccess::Observe).await?);
    assert!(!rights.may_run_commands(SUBJECT).await?);
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_access_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_access_dylib() {
    contract(Mode::Dylib).await.unwrap();
}
