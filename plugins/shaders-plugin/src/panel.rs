//! The panel in an attached client: a control for everything the windows' shaders offer.
//!
//! It never waits. What a person does goes to one task per attachment, which has the windows
//! carry it out and reads what they draw while the panel is open. While a change is on its way,
//! newer values of the same slider take the place of older ones.

mod knob;
mod look;
mod screen;
#[cfg(test)]
mod tests;
mod view;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bmux_attach_input_protocol::kept::{KeptPresentation, follow_state};
use bmux_plugin::AsyncServiceClient;
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_ui::{Mount, MountedUi, UiHandle};
use bmux_shaders_plugin_api::shaders_types::ShaderCommand;
use switchy_async::sync::mpsc;

use crate::declaration::provides::{shaders_control_v1, shaders_state_v1};
use look::Palette;
use screen::{Ask, Screen};

/// How often windows are read while the panel is open.
const LOOK: Duration = Duration::from_millis(500);
/// The least time between changes sent: windows draw no faster.
const BEAT: Duration = Duration::from_millis(16);

type Server = Arc<Mutex<Option<AsyncServiceClient>>>;

/// The panel of one attachment, taken down when dropped.
pub struct Shown {
    screen: MountedUi<Screen>,
    server: Server,
    asks: mpsc::UnboundedSender<Ask>,
}

impl Shown {
    /// Mount the panel, closed. The returned task does what it is asked.
    pub fn mount(
        presentation: &KeptPresentation,
    ) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let (asks, asked) = mpsc::unbounded_channel();
        let layout = screen::layout_request(false);
        let target = PluginSurfaceTarget::Layout(layout.id.clone());
        let screen = MountedUi::mount(
            &presentation.scope(),
            Screen::new(asks.clone()),
            Mount::new(presentation.plugin_id(), "shaders", target)
                .input(bmux_attach_input_protocol::endpoint("bmux.shaders.panel")),
            Some(layout),
        );
        let server = Server::default();
        let work = follow(screen.handle(), Arc::clone(&server), asked);
        (
            Self {
                screen,
                server,
                asks,
            },
            work,
        )
    }

    /// Open the panel on the windows `server` knows, or close it when it is open.
    pub fn toggle(&self, server: AsyncServiceClient) {
        let mut opened = false;
        self.screen.update(|screen| {
            screen.open = !screen.open;
            opened = screen.open;
        });
        if opened {
            *self.server.lock().unwrap_or_else(PoisonError::into_inner) = Some(server);
            let _ = self.asks.send(Ask::Look);
        }
    }

    /// Follow the theme until the activation `host` belongs to ends.
    pub fn follow_theme(
        &self,
        host: &PluginHostServices,
    ) -> Result<impl Future<Output = ()> + Send + 'static, String> {
        let mut theme = follow_state(
            host,
            bmux_appearance::RUNTIME_APPEARANCE_STATE_KIND.as_str(),
            bmux_appearance::RuntimeAppearance::default(),
        )?;
        let screen = self.screen.handle();
        Ok(async move {
            loop {
                let look = Palette::from_appearance(&theme.borrow_and_update());
                screen.update_if(|screen| {
                    let changed = screen.look != look;
                    screen.look = look;
                    changed && screen.open
                });
                if theme.changed().await.is_err() {
                    return;
                }
            }
        })
    }
}

async fn follow(screen: UiHandle<Screen>, server: Server, mut asked: mpsc::UnboundedReceiver<Ask>) {
    loop {
        let open = screen.read(|screen| screen.open).unwrap_or(false);
        let first = switchy_async::select! {
            ask = asked.recv() => match ask {
                Some(ask) => ask,
                None => return,
            },
            // Nothing is read while nobody looks.
            () = bmux_plugin_sdk::rt::time::sleep(LOOK), if open => Ask::Look,
        };
        let mut asks = vec![first];
        while let Ok(ask) = asked.try_recv() {
            asks.push(ask);
        }
        let route = server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(route) = route else { continue };
        let control = shaders_control_v1::v1::Client::remote(route.clone());
        for ask in asks {
            let Ask::Change(window, command) = ask else {
                continue;
            };
            let done = if matches!(command, ShaderCommand::Set { .. }) {
                // The registry joins those the window did not take yet.
                control.send(Some(window), command).await
            } else {
                control
                    .run(Some(window), command)
                    .await
                    .map(|done| done.map(|_| ()))
            };
            let error = match done {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error,
                Err(error) => error.message,
            };
            screen.update(|screen| {
                screen.forget_pending();
                screen.notice = Some(error);
            });
        }
        match shaders_state_v1::v1::Client::remote(route).windows().await {
            Ok(windows) => screen.update_if(|screen| screen.show(windows) && screen.open),
            Err(error) => screen.update_if(|screen| {
                let changed = screen.notice.as_ref() != Some(&error.message);
                screen.notice = Some(error.message);
                changed && screen.open
            }),
        }
        bmux_plugin_sdk::rt::time::sleep(BEAT).await;
    }
}
