//! The tab-bar plugin's generated providers and command handlers, run in
//! both packaging modes by `TestHost`.
//!
//! Status items and toasts are namespaced by the caller the host attributes
//! to each call (here the test host itself), the same bundled and as checked
//! frames from a dynamic library. Visibility commands belong to the attach
//! client's presentation, so the plugin refuses them. The plugin publishes
//! its retained snapshots on the activation's event bus in both modes.

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TEST_CALLER, TestHost, both_modes};
use bmux_tab_bar_plugin_api::status_items_list::{self, Severity};
use bmux_tab_bar_plugin_api::{
    notifications, presentation_actions, status_items, status_items_state,
};
use switchy_uuid::Uuid;

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_tab_bar_plugin::plugin_crate())
        .await?;

    let items = host.remote::<status_items::v1::Client>();
    items
        .set_status_item("build".into(), "ok".into(), Severity::Success, 5, None)
        .await?
        .expect("the item is accepted");
    assert!(matches!(
        items
            .set_status_item(" ".into(), "x".into(), Severity::Normal, 0, None)
            .await?,
        Err(status_items::StatusItemError::InvalidArgument { .. })
    ));
    let listed = host
        .remote::<status_items_state::v1::Client>()
        .list_status_items(Some(TEST_CALLER.into()))
        .await?;
    assert_eq!(
        listed
            .iter()
            .map(|item| (item.owner.as_str(), item.id.as_str(), item.text.as_str()))
            .collect::<Vec<_>>(),
        [(TEST_CALLER, "build", "ok")],
        "{mode:?}: items belong to the caller the host attributed"
    );
    // The retained status item snapshot is published on the activation's
    // bus in both modes (over plug-rt as a dylib).
    let mut published = host.subscribe::<status_items_list::StatusItemSnapshot>()?;
    let snapshot = published
        .next()
        .await
        .expect("the retained snapshot replays")?;
    assert_eq!(
        snapshot
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["build"],
        "{mode:?}: the snapshot carries the caller's item"
    );
    assert!(items.clear_status_item("build".into()).await?);
    let cleared = published.next().await.expect("the clear is published")?;
    assert!(cleared.items.is_empty(), "{mode:?}: {cleared:?}");
    assert_eq!(items.clear_status_items().await?, 0);

    let toasts = host.remote::<notifications::v1::Client>();
    let id = toasts
        .notify("Deploy finished".into(), None, Severity::Info, Some(10_000))
        .await?
        .expect("the toast is accepted");
    assert!(!toasts.dismiss(Uuid::from_u128(1)).await?);
    assert!(toasts.dismiss(id).await?);

    // A group action validates its selection before any host call.
    let refused = host
        .remote::<presentation_actions::v2::Client>()
        .move_selection("left".into(), Vec::new(), Uuid::nil())
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.message.contains("expected 1–4096 tabs")),
        "{mode:?}: {refused:?}"
    );

    for command in ["toggle", "show", "hide"] {
        let refused = host.command("bmux.tab_bar", command, &[]).await;
        assert!(
            refused.as_ref().is_err_and(|error| error
                .message
                .contains("only apply inside an attach client showing the tab bar")),
            "{mode:?} {command}: {refused:?}"
        );
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn tab_bar_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
