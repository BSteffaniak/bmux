//! The presenter's managed hosting providers, run in both packaging modes by
//! `TestHost`.
//!
//! A managed host is created from a deck file, viewed by a connected client
//! (calls carry its client id, as calls on a client's connection do),
//! navigated, and reloaded by the plugin's own source watcher: a plug-rt
//! task that polls the file on a plug-rt timer and parses it on the blocking
//! pool. Stopping it settles the owner and lets the instance retire.

use std::time::Duration;

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_presenter_plugin_api::{presenter_host_v1, presenter_host_v2, presenter_view_v2};
use presenter_view_v2::{Action, Cursor, Error as ViewError, InteractionMode, Poll};
use switchy_uuid::Uuid;

const PLUGIN: &str = "bmux.presenter";
const VIEWER: Uuid = Uuid::from_u128(0x5EE);

fn failed(context: &str, error: impl std::fmt::Debug) -> author::Error {
    author::Error::failed(format!("{context}: {error:?}"))
}

/// A private directory for one mode's deck.
fn deck_dir(mode: Mode) -> std::path::PathBuf {
    let root = std::env::var_os("BMUX_TEST_TMP_ROOT").map_or_else(std::env::temp_dir, Into::into);
    let dir = root.join(format!(
        "presenter-both-modes-{}-{mode:?}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create the deck directory");
    dir
}

/// Poll the host until `ready` holds for a snapshot, within a bound.
async fn poll_until(
    view: &presenter_view_v2::v1::Client,
    host_id: &str,
    participant: &str,
    ready: impl Fn(&presenter_view_v2::Snapshot) -> bool,
) -> author::Result<presenter_view_v2::Snapshot> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = view
            .snapshot(host_id.to_owned(), participant.to_owned())
            .await?
            .map_err(|error| failed("snapshot", error))?;
        if ready(&snapshot) {
            return Ok(snapshot);
        }
        if std::time::Instant::now() >= deadline {
            return Err(author::Error::failed(format!(
                "the managed host did not reach the expected state: cursor {:?}",
                snapshot.cursor
            )));
        }
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
}

fn deck_text(snapshot: &presenter_view_v2::Snapshot) -> String {
    String::from_utf8_lossy(&snapshot.public_deck_json).into_owned()
}

async fn contract(mode: Mode) -> author::Result<()> {
    let dir = deck_dir(mode);
    let source = dir.join("deck.md");
    std::fs::write(&source, "# Opening\n\nfirst\n\n---\n\n# Middle\n\nsecond\n")
        .map_err(|error| failed("write deck", error))?;
    // Credentials need at least 32 bytes.
    let presenter = format!("presenter-{}", Uuid::new_v4());
    let host = TestHost::new(mode)
        .load(bmux_presenter_plugin::plugin_crate())
        .await?;

    // A missing deck fails creation without registering a host.
    let manage = host.remote::<presenter_host_v1::v1::Client>();
    let missing = manage
        .start(
            dir.join("absent.md").to_string_lossy().into_owned(),
            true,
            presenter.clone(),
            None,
            false,
        )
        .await?;
    assert!(missing.is_err(), "{mode:?}: {missing:?}");
    assert!(manage.list().await?.is_empty());

    // Trusted creation without playbooks is the same host; with them it
    // needs the playbook provider, which this host does not have.
    let trusted = host.remote::<presenter_host_v2::v1::Client>();
    let refused = trusted
        .start(
            source.to_string_lossy().into_owned(),
            true,
            presenter.clone(),
            None,
            false,
            true,
        )
        .await?;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.contains("unavailable playbook provider")),
        "{mode:?}: {refused:?}"
    );
    let plain = trusted
        .start(
            source.to_string_lossy().into_owned(),
            true,
            presenter.clone(),
            None,
            false,
            false,
        )
        .await?
        .map_err(|error| failed("trusted start", error))?;

    // A live-reloading host from the deck file.
    let info = manage
        .start(
            source.to_string_lossy().into_owned(),
            true,
            presenter.clone(),
            None,
            true,
        )
        .await?
        .map_err(|error| failed("start", error))?;
    let mut listed: Vec<String> = manage.list().await?.into_iter().map(|h| h.id).collect();
    listed.sort();
    let mut expected = vec![plain.id.clone(), info.id.clone()];
    expected.sort();
    assert_eq!(listed, expected);

    // Viewing needs a connected client.
    let anonymous = host.remote::<presenter_view_v2::v1::Client>();
    assert_eq!(
        anonymous
            .authenticate(
                info.id.clone(),
                Some(presenter.clone()),
                InteractionMode::Shared
            )
            .await?
            .map(|participant| participant.id),
        Err(ViewError::Authentication)
    );
    let view = host.remote_as_client::<presenter_view_v2::v1::Client>(VIEWER);
    let participant = view
        .authenticate(
            info.id.clone(),
            Some(presenter.clone()),
            InteractionMode::Shared,
        )
        .await?
        .map_err(|error| failed("authenticate", error))?;
    assert_eq!(participant.cursor.run_id, info.run_id);
    // Participants are bound to the client that authenticated them.
    let other = host.remote_as_client::<presenter_view_v2::v1::Client>(Uuid::from_u128(0x0BE));
    assert_eq!(
        other
            .snapshot(info.id.clone(), participant.id.clone())
            .await?
            .map(|snapshot| snapshot.cursor),
        Err(ViewError::Authentication)
    );

    let first = view
        .snapshot(info.id.clone(), participant.id.clone())
        .await?
        .map_err(|error| failed("snapshot", error))?;
    assert!(deck_text(&first).contains("Opening"));
    assert!(
        first.notes.as_deref().unwrap_or_default().is_empty(),
        "{mode:?}: the deck has no presenter notes: {:?}",
        first.notes
    );
    let unchanged = view
        .poll(
            info.id.clone(),
            participant.id.clone(),
            Some(first.cursor.clone()),
        )
        .await?
        .map_err(|error| failed("poll", error))?;
    assert!(matches!(unchanged, Poll::Unchanged { .. }), "{unchanged:?}");

    // Navigation through the host's action ledger.
    let action_id = participant.next_action_id.unwrap_or(1);
    let acknowledged = view
        .submit(
            info.id.clone(),
            participant.id.clone(),
            action_id,
            first.cursor.clone(),
            Action::Next,
        )
        .await?
        .map_err(|error| failed("submit", error))?;
    assert_eq!(acknowledged.action_id, action_id);
    let moved = view
        .snapshot(info.id.clone(), participant.id.clone())
        .await?
        .map_err(|error| failed("snapshot", error))?;
    assert_ne!(moved.slide_id, first.slide_id, "{mode:?}: next moved");
    // A stale cursor is fenced.
    let stale = Cursor {
        revision: first.cursor.revision,
        ..moved.cursor.clone()
    };
    assert_eq!(
        view.submit(
            info.id.clone(),
            participant.id.clone(),
            action_id + 1,
            stale,
            Action::Previous,
        )
        .await?
        .map(|ack| ack.action_id),
        Err(ViewError::Stale)
    );

    // The plugin's watcher reloads the deck when its file changes.
    std::fs::write(
        &source,
        "# Opening\n\nfirst\n\n---\n\n# Middle\n\nsecond\n\n---\n\n# Closing\n\nthird\n",
    )
    .map_err(|error| failed("rewrite deck", error))?;
    let reloaded = poll_until(&view, &info.id, &participant.id, |snapshot| {
        deck_text(snapshot).contains("Closing")
    })
    .await?;
    assert!(reloaded.cursor.deck_revision > first.cursor.deck_revision);
    // An explicit reload of an unknown host names it.
    assert!(manage.reload("no-such-host".into()).await?.is_err());
    manage
        .reload(info.id.clone())
        .await?
        .map_err(|error| failed("reload", error))?;

    view.leave(info.id.clone(), participant.id.clone()).await?;
    assert_eq!(
        view.snapshot(info.id.clone(), participant.id.clone())
            .await?
            .map(|snapshot| snapshot.cursor),
        Err(ViewError::Authentication),
        "{mode:?}: a participant that left is gone"
    );

    // Present commands need a standalone CLI invocation.
    let refused = host
        .command(PLUGIN, "present-check", &[&source.to_string_lossy()])
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.message.contains("standalone CLI invocation")),
        "{mode:?}: {refused:?}"
    );

    // Stopping settles each owner; with none left the instance retires.
    for id in [info.id, plain.id] {
        manage
            .stop(id)
            .await?
            .map_err(|error| failed("stop", error))?;
    }
    assert!(manage.list().await?.is_empty());
    assert!(manage.stop("no-such-host".into()).await?.is_err());
    host.shutdown().await?;
    std::fs::remove_dir_all(&dir).map_err(|error| failed("remove deck", error))?;
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_hosting_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

/// Retirement is refused while a managed presentation is still active.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_waits_for_managed_hosts_to_stop() {
    both_modes(|mode| async move {
        let dir = deck_dir(mode);
        let source = dir.join("deck.md");
        std::fs::write(&source, "# Only\n\nslide\n").map_err(|error| failed("write", error))?;
        let host = TestHost::new(mode)
            .load(bmux_presenter_plugin::plugin_crate())
            .await?;
        host.remote::<presenter_host_v1::v1::Client>()
            .start(
                source.to_string_lossy().into_owned(),
                true,
                format!("presenter-{}", Uuid::new_v4()),
                None,
                true,
            )
            .await?
            .map_err(|error| failed("start", error))?;
        let retired = host.shutdown().await;
        assert!(
            retired.as_ref().is_err_and(|error| error
                .message
                .contains("managed presentations remain active")),
            "{mode:?}: {retired:?}"
        );
        std::fs::remove_dir_all(&dir).map_err(|error| failed("remove deck", error))?;
        Ok(())
    })
    .await
    .unwrap();
}
