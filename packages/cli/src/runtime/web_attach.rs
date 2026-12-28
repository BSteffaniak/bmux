//! Local read-only browser attachment and explicit terminal mirroring.
use std::path::Path;

use super::attach::observer::attach_observer_channel;
use super::attach::observer::transport::{generation, project_frame};
use super::{ConnectionContext, ConnectionPolicyScope, connect_with_context};
use bmux_error::{Context, Result};

fn start_browser_observer(
    feed_publisher: bmux_web_host::SnapshotPublisher,
    control: bmux_web_host::ViewControl,
) -> (
    super::attach::observer::AttachObserverPublisher,
    super::attach::observer::AttachObserver,
) {
    let (mut publisher, observer) = attach_observer_channel();
    let epoch = observer.epoch();
    let mut browser = bmux_web_host::BrowserPublisher::new(feed_publisher, control.clone());
    // Frames are prepared for what the feed's viewers declared, as the web host prepares its
    // own (`BrowserPublisher::picture_capabilities`): a viewer that negotiated pictures gets
    // native draws, every other viewer the cells.
    let demand = control.clone();
    publisher.set_picture_capabilities_source(move || demand.picture_capabilities());
    let status_control = control;
    publisher.set_rejection(move |message| {
        status_control.set_presentation_status(message);
        if let Some(message) = message { switchy_process::eprintln!("{message}; retaining the last complete browser frame until the next source or viewport update"); }
    });
    publisher.set_delivery(move |snapshot| {
        bmux_error::ensure!(
            snapshot.epoch == epoch,
            "browser observer epoch changed unexpectedly"
        );
        let frame = project_frame(snapshot).context("browser presentation rejected")?;
        browser.publish_frame(frame)?;
        Ok(())
    });
    (publisher, observer)
}

pub(super) use bmux_config::web::WebOptions;

fn configure_browser_host(
    assets: std::path::PathBuf,
    web_only: bool,
    settings: bmux_config::WebConfig,
) -> bmux_web_host::HostConfig {
    let mut config = bmux_web_host::HostConfig::new(assets);
    config.port = settings.port;
    config.host = settings.host;
    config.public_host = settings.public_host;
    config.allowed_hosts = settings.allowed_hosts;
    config.auth_mode = match settings.auth {
        bmux_config::WebAuth::None => bmux_web_host::AuthMode::None,
        bmux_config::WebAuth::Token => bmux_web_host::AuthMode::Token,
    };
    config.viewport_mode = if web_only {
        bmux_web_host::ViewportMode::Resizable
    } else {
        bmux_web_host::ViewportMode::Observer
    };
    config
}

fn print_browser_addresses(host: &bmux_web_host::HostHandle) {
    if host.address().ip().is_unspecified() {
        switchy_process::eprintln!(
            "Listening on {} (all {} interfaces)",
            host.address(),
            if host.address().is_ipv4() {
                "IPv4"
            } else {
                "IPv6"
            }
        );
        switchy_process::eprintln!("Local browser URL: {}", host.bootstrap_url());
        switchy_process::eprintln!(
            "LAN access: replace the URL host with this computer's IP or DNS name (keep the port and any token fragment)."
        );
    } else {
        switchy_process::eprintln!("Read-only browser view: {}", host.bootstrap_url());
    }
}

async fn resolve_selected_browser_config(
    assets: Option<&Path>,
    web_only: bool,
    web_options: WebOptions<'_>,
) -> Result<bmux_web_host::HostConfig> {
    let paths = match &*super::slot::active_slot() {
        super::slot::ActiveSlotState::Resolved { slot, .. } => {
            bmux_config::ConfigPaths::for_slot(slot)
        }
        _ => bmux_config::ConfigPaths::default(),
    };
    let settings = bmux_config::BmuxConfig::load_with_paths_and_overrides(
        &paths,
        &bmux_config::ConfigLoadOverrides::for_process(),
    )?;
    let settings = bmux_config::web::resolve(settings.web, web_options)?;
    let assets = bmux_config::web::assets(assets.map(Path::to_path_buf), None);
    let assets =
        bmux_web_host::resolve_assets_with_cache(assets, bmux_config::web::cache_root(&paths))
            .await
            .context("browser asset setup")?;
    Ok(configure_browser_host(assets, web_only, settings))
}

/// Connect the browser view's attachment, and how it reconnects in place to
/// the same target (as `bmux attach` does).
async fn connect_browser_view(
    connection_context: ConnectionContext<'_>,
) -> Result<(
    bmux_client::BmuxClient,
    super::attach::reconnect::AttachReconnect,
)> {
    let client = connect_with_context(
        ConnectionPolicyScope::Normal,
        "bmux-web-attach",
        connection_context,
    )
    .await?;
    let reconnect = super::bootstrap::explicit_attach_reconnect(&client);
    Ok((client, reconnect))
}

pub(super) async fn run(
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
    assets: Option<&Path>,
    web_only: bool,
    web_options: WebOptions<'_>,
    connection_context: ConnectionContext<'_>,
) -> Result<u8> {
    let provider = super::attach::provider::resolve(target)?;
    bmux_error::ensure!(
        provider.requires_fallback_client(),
        "browser presentation currently requires a local retained attach"
    );
    let config = resolve_selected_browser_config(assets, web_only, web_options).await?;
    let limits = bmux_web_host::Limits::default();
    let (feed_publisher, feed) = bmux_web_host::snapshot_feed(limits.max_snapshot_bytes)?;
    let mut host = bmux_web_host::start(config, feed).await?;
    let mut requests = host
        .take_viewport_requests()
        .context("browser viewport channel")?;
    let control = host.view_control();
    let resize_control = control.clone();
    let (publisher, mut observer) = start_browser_observer(feed_publisher, control);
    let (client, reconnect) = connect_browser_view(connection_context).await?;
    let (driver, viewport) =
        super::attach::headless::headless_attach_channel(super::attach::input::TerminalGeometry {
            cols: 80,
            rows: 24,
        })?;
    print_browser_addresses(&host);
    let attach = async {
        if web_only {
            Box::pin(
                super::attach::runtime::run_session_attach_with_client_headless(
                    client,
                    target,
                    follow,
                    global,
                    None,
                    driver,
                    publisher,
                    Some(reconnect),
                ),
            )
            .await
        } else {
            Box::pin(
                super::attach::runtime::run_session_attach_with_client_observer(
                    client,
                    target,
                    follow,
                    global,
                    None,
                    publisher,
                    Some(reconnect),
                ),
            )
            .await
        }
    };
    switchy_async::pin!(attach);
    // Keep the signal receiver alive across select iterations. Recreating it
    // can discard an interrupt when another ready branch wins the same wake.
    let interrupt = switchy_async::signal::ctrl_c();
    switchy_async::pin!(interrupt);
    let mut stopping = false;
    let shutdown_deadline = switchy_async::time::sleep(std::time::Duration::from_secs(2));
    switchy_async::pin!(shutdown_deadline);
    let outcome: Result<u8> = loop {
        switchy_async::select! {
            result = &mut attach => break result.map(|outcome| outcome.status_code),
            changed = observer.changed() => {
                if changed.is_err() {
                    host.invalidate_view();
                    break Err(bmux_error::err!("browser presentation source closed"));
                }
            }
            request = requests.recv(), if web_only && !stopping => {
                let Some(request) = request else {
                    break Err(bmux_error::err!("browser viewport source closed"));
                };
                if observer.latest().is_some_and(|snapshot| generation(&snapshot) == request.generation)
                {
                    let control = resize_control.clone();
                    viewport.resize_if(request.cols, request.rows, move || control.is_current(&request))?;
                }
            }
            signal = &mut interrupt, if web_only && !stopping => {
                signal.context("browser attachment shutdown signal")?;
                host.invalidate_view();
                viewport.close();
                shutdown_deadline.as_mut().reset(
                    switchy_async::time::Instant::now() + std::time::Duration::from_secs(2),
                );
                stopping = true;
            }
            () = &mut shutdown_deadline, if stopping => {
                // Detach is best-effort when the server does not acknowledge it.
                // Dropping the attachment releases only this connection, never
                // the server-owned process. The host must still close below.
                break Ok(0);
            }
        }
    };
    host.invalidate_view();
    host.shutdown().await;
    outcome
}
