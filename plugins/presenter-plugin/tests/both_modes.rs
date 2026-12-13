//! The presenter's managed hosting providers, run in both packaging modes by
//! `TestHost`.
//!
//! A managed host is created from a deck file, viewed by a connected client
//! (calls carry its client id, as calls on a client's connection do),
//! navigated, and reloaded by the plugin's own source watcher: a plug-rt
//! task that polls the file on a plug-rt timer and parses it on the blocking
//! pool. Stopping it settles the owner and lets the instance retire.

use bmux_test_support::wait::HANG_GUARD;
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
    let deadline = std::time::Instant::now() + HANG_GUARD;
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

// ---- Standalone CLI commands --------------------------------------------------
//
// Playback, hosting and joining run the terminal UI runtime, the browser host
// and the TLS transport, which call the runtime of the image they are linked
// into: the host's own in a bundled build, plug-rt inside the dynamic library.
// They run until interrupted, as Ctrl-C stops them from a terminal.

#[cfg(unix)]
use bmux_test_support::wait::HANG_GUARD as DEADLINE;
#[cfg(unix)]
use std::sync::Arc;

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// A loopback port nothing listens on right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("reserve a loopback port")
        .port()
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// A private (0600) file, as credentials and TLS keys must be.
fn private_file(path: &std::path::Path, contents: &[u8]) {
    std::fs::write(path, contents).expect("write a private file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("make the file private");
    }
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// Run one standalone command, checking it with `check` while it runs, then
/// interrupt it until it returns. The test keeps its own interrupt listener,
/// so an interrupt raised before the command listens is ignored.
async fn interrupted<C, F>(
    host: &TestHost,
    command: &str,
    arguments: &[&str],
    check: C,
) -> author::Result<()>
where
    C: FnOnce() -> F,
    F: std::future::Future<Output = author::Result<()>>,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    let _ignored =
        switchy_async::signal::unix::signal(switchy_async::signal::unix::SignalKind::interrupt())
            .map_err(|error| failed("listen for interrupts", error))?;
    let done = AtomicBool::new(false);
    let run = async {
        let result = host.cli_command(PLUGIN, command, arguments).await;
        done.store(true, Ordering::SeqCst);
        result
    };
    let drive = async {
        let checked = check().await;
        let deadline = std::time::Instant::now() + DEADLINE;
        while !done.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            // SAFETY: signals this process; its own listener keeps it alive.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGINT);
            }
            switchy_async::time::sleep(Duration::from_millis(100)).await;
        }
        checked
    };
    let (exit, checked) = switchy_async::join!(run, drive);
    checked?;
    assert_eq!(exit?, 0, "{command} exits cleanly when interrupted");
    Ok(())
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// Browser assets the web host serves (it checks only their presence, size
/// and WebAssembly headers).
fn browser_assets(dir: &std::path::Path) -> std::path::PathBuf {
    let assets = dir.join("web-assets");
    std::fs::create_dir_all(&assets).expect("create the asset directory");
    for name in [
        "index.html",
        "bootstrap.js",
        "canvas-viewer.js",
        "live-viewer.js",
        "live-page.js",
        "style.css",
        "bmux_web_renderer.js",
        "presenter-adapter.js",
        "bmux_presenter.js",
    ] {
        std::fs::write(assets.join(name), b"// fixture\n").expect("write an asset");
    }
    for name in ["bmux_web_renderer_bg.wasm", "bmux_presenter_bg.wasm"] {
        std::fs::write(assets.join(name), b"\0asm\x01\0\0\0").expect("write an asset");
    }
    assets
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// One HTTP/1.1 GET against the loopback browser host.
async fn http_get(port: u16, path: &str) -> std::io::Result<String> {
    use switchy_async::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = switchy_async::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let mut response = Vec::new();
    switchy_async::time::timeout(
        DEADLINE,
        (&mut stream).take(1 << 20).read_to_end(&mut response),
    )
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// The audience deck a browser document carries (its `content` bytes).
fn published_deck(response: &str) -> Option<String> {
    let (_, body) = response.split_once("\r\n\r\n")?;
    let document: serde_json::Value = serde_json::from_str(body).ok()?;
    let content: Vec<u8> = document["content"]
        .as_array()?
        .iter()
        .map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
        .collect::<Option<_>>()?;
    String::from_utf8(content).ok()
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// `present play --web-only`: headless playback publishes the deck to a
/// browser host served by the web host library.
async fn headless_play(mode: Mode) -> author::Result<()> {
    let dir = deck_dir(mode);
    let source = dir.join("deck.md");
    std::fs::write(&source, "# Opening\n\nfirst\n\n---\n\n# Middle\n\nsecond\n")
        .map_err(|error| failed("write deck", error))?;
    let assets = browser_assets(&dir);
    let port = free_port().to_string();
    let host = TestHost::new(mode)
        .load(bmux_presenter_plugin::plugin_crate())
        .await?;
    let source_arg = source.to_string_lossy().into_owned();
    let assets_arg = assets.to_string_lossy().into_owned();
    let arguments = [
        source_arg.as_str(),
        "--web-only",
        "--web-assets",
        assets_arg.as_str(),
        "--web-port",
        port.as_str(),
        "--web-auth",
        "none",
    ];
    let port: u16 = port.parse().expect("a port");
    interrupted(&host, "present-play", &arguments, || async move {
        let deadline = std::time::Instant::now() + DEADLINE;
        loop {
            let response = http_get(port, "/document?version=1").await;
            if let Ok(response) = &response
                && response.starts_with("HTTP/1.1 200")
                && published_deck(response).is_some_and(|deck| deck.contains("# Opening"))
            {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(author::Error::failed(format!(
                    "{mode:?}: the browser host never served the deck: {response:?}"
                )));
            }
            switchy_async::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    host.shutdown().await?;
    std::fs::remove_dir_all(&dir).map_err(|error| failed("remove deck", error))?;
    Ok(())
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// A participant of a standalone TLS host, authenticated as the presenter
/// (with a credential) or as public audience.
async fn participant(
    port: u16,
    ca: &[u8],
    credential: Option<String>,
    mode: bmux_presenter_runtime::InteractionMode,
) -> author::Result<(bmux_presenter_runtime::transport::Client, Option<u64>)> {
    use bmux_presenter_runtime::{Response, transport};
    let tls = transport::tls_client_config(ca).map_err(|error| failed("trust", error))?;
    let deadline = std::time::Instant::now() + DEADLINE;
    let mut client = loop {
        match transport::Client::connect_tls(
            ([127, 0, 0, 1], port).into(),
            "localhost".into(),
            Arc::clone(&tls),
            4 * 1024 * 1024,
            DEADLINE,
        )
        .await
        {
            Ok(client) => break client,
            Err(error) if std::time::Instant::now() >= deadline => {
                return Err(failed("connect to the TLS host", error));
            }
            Err(_) => switchy_async::time::sleep(Duration::from_millis(100)).await,
        }
    };
    match client
        .authenticate(credential, mode)
        .await
        .map_err(|error| failed("authenticate", error))?
    {
        Response::Authenticated { next_action_id, .. } => Ok((client, next_action_id)),
        other => Err(failed("authenticate", other)),
    }
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
async fn snapshot(
    client: &mut bmux_presenter_runtime::transport::Client,
) -> author::Result<bmux_presenter_runtime::protocol::Snapshot> {
    use bmux_presenter_runtime::{Poll, Request, Response};
    match client
        .request(Request::Snapshot)
        .await
        .map_err(|error| failed("snapshot", error))?
    {
        Response::Poll(Poll::Snapshot { snapshot, .. }) => Ok(*snapshot),
        other => Err(failed("snapshot", other)),
    }
}

#[cfg(unix)] // Only the standalone commands use it; they stop on SIGINT.
/// `present host`: a standalone TLS host the presenter navigates and an
/// audience participant follows, over the TLS transport.
async fn tls_host(mode: Mode) -> author::Result<()> {
    use bmux_presenter_runtime::{Action, InteractionMode, Request, Response, Submission};
    let dir = deck_dir(mode);
    let source = dir.join("deck.md");
    std::fs::write(&source, "# Opening\n\nfirst\n\n---\n\n# Middle\n\nsecond\n")
        .map_err(|error| failed("write deck", error))?;
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])
        .map_err(|error| failed("certificate", error))?;
    let ca = certificate.cert.pem();
    let (cert, key, credential) = (
        dir.join("cert.pem"),
        dir.join("key.pem"),
        dir.join("presenter"),
    );
    private_file(&cert, ca.as_bytes());
    private_file(&key, certificate.signing_key.serialize_pem().as_bytes());
    let secret = format!("presenter-{}", Uuid::new_v4().simple());
    private_file(&credential, secret.as_bytes());
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let host = TestHost::new(mode)
        .load(bmux_presenter_plugin::plugin_crate())
        .await?;
    let (source_arg, cert_arg, key_arg, credential_arg) = (
        source.to_string_lossy().into_owned(),
        cert.to_string_lossy().into_owned(),
        key.to_string_lossy().into_owned(),
        credential.to_string_lossy().into_owned(),
    );
    let arguments = [
        source_arg.as_str(),
        "--listen",
        listen.as_str(),
        "--cert",
        cert_arg.as_str(),
        "--key",
        key_arg.as_str(),
        "--presenter-credential",
        credential_arg.as_str(),
        "--public-read",
    ];
    interrupted(&host, "present-host", &arguments, || async move {
        let (mut presenter, next) =
            participant(port, ca.as_bytes(), Some(secret), InteractionMode::Shared).await?;
        let (mut audience, _) =
            participant(port, ca.as_bytes(), None, InteractionMode::ReceiveOnly).await?;
        let first = snapshot(&mut presenter).await?;
        let slides: Vec<_> = first
            .deck
            .slides
            .iter()
            .map(|slide| slide.id.clone())
            .collect();
        assert_eq!(slides.len(), 2, "{mode:?}");
        assert_eq!(
            snapshot(&mut audience).await?.state.slide_id,
            Some(slides[0].clone())
        );
        let submitted = presenter
            .request(Request::Submit(Submission {
                action_id: next.unwrap_or(1),
                expected: first.cursor.clone(),
                action: Action::Navigate(bmux_presenter::NavigationAction::Next),
            }))
            .await
            .map_err(|error| failed("navigate", error))?;
        assert!(
            matches!(submitted, Response::Acknowledged(_)),
            "{mode:?}: {submitted:?}"
        );
        // The audience follows the presenter's slide.
        let followed = snapshot(&mut audience).await?;
        assert_eq!(followed.state.slide_id, Some(slides[1].clone()), "{mode:?}");
        assert!(followed.cursor.revision > first.cursor.revision);
        Ok(())
    })
    .await?;
    host.shutdown().await?;
    std::fs::remove_dir_all(&dir).map_err(|error| failed("remove deck", error))?;
    Ok(())
}

/// Both commands in one test: interrupts are process-wide, so they must not
/// overlap another command that stops on one. Unix only: the test interrupts
/// them with SIGINT.
#[cfg(unix)]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_play_and_tls_host_in_both_modes() {
    both_modes(|mode| async move {
        headless_play(mode).await?;
        tls_host(mode).await
    })
    .await
    .unwrap();
}
