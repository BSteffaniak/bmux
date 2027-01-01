//! The looks the Appearance panel shows, tries and keeps.
//!
//! A look is tried through the view's one preview, so whatever ends the preview (Esc, a lost
//! client, its lease) puts back what was there. Keeping it for all windows makes it the default
//! and brings it to every view that follows the default, at once and without a call from its
//! client; a view that kept a look of its own stays as it is.

use super::{Own, ThemePlugin, View, default_snapshot, select_default};
use crate::control_contract::appearance_origins_v1::{self, Origins};
use crate::control_contract::appearance_v1::{self, Draft};
use crate::control_contract::appearance_v2::{self, Changes, Entry, Gallery};
use crate::control_contract::appearance_v3::{Look, Window};
use crate::control_contract::provides::appearance_origins_v1::v1::AppearanceOriginsV1;
use crate::control_contract::provides::appearance_v1::v1::AppearanceV1;
use crate::control_contract::provides::appearance_v2::v1::AppearanceV2;
use crate::control_contract::provides::appearance_v3::v1::AppearanceV3;
use crate::control_contract::theme_control_v1::Snapshot;
use crate::looks::{self, Overrides};
use crate::panel::{self, Opened, Section, Shown};
use crate::{
    NativeCommandContext, Ports, ThemeHost, ThemeSelection, packages, resolve_live_selection,
};
use bmux_attach_input_protocol::kept::KeptPresentation;
use bmux_clients_plugin_api::clients_run_v1;
use bmux_plugin_sdk::author::{self, Activation, Call};
use bmux_shaders_plugin_api::shaders_chosen_v1::{Choice, Chosen};
use std::sync::{Arc, PoisonError};
use switchy_thread::sync::atomic::Ordering;
use switchy_uuid::Uuid;

impl View {
    /// Take the changes and shaders of all windows again.
    pub(super) fn forget_changes(&self, host: &mut ThemeHost) {
        self.set_changes(None);
        host.look.borders = None;
        host.look.effects = None;
    }

    fn set_changes(&self, changes: Option<Own>) {
        *self.changes.lock().unwrap_or_else(PoisonError::into_inner) = changes;
    }

    /// Take the look chosen for all windows while this view had a preview.
    pub(super) async fn catch_up(&self, host: &ThemeHost) {
        if !self.behind.load(Ordering::Acquire) || self.state.preview.lock().await.is_some() {
            return;
        }
        self.behind.store(false, Ordering::Release);
        if let Err(error) = self.settle(host, None, true).await {
            switchy_log::warn!(%error, "the look chosen for all windows was not applied");
        }
    }
}

impl ThemePlugin {
    /// Bring the default to the views that follow it, except `chosen_in`.
    async fn bring_default(
        views: Vec<Arc<View>>,
        host: ThemeHost,
        chosen_in: Option<switchy_uuid::Uuid>,
    ) {
        for view in views {
            if Some(view.owner) == chosen_in {
                continue;
            }
            let _operation = view.operation.lock().await;
            if view.closed.load(Ordering::Acquire)
                || view.explicit.load(Ordering::Acquire)
                || view.state.check_recovery().is_err()
                || view.state.selection.lock().await.is_none()
            {
                continue;
            }
            view.behind.store(true, Ordering::Release);
            let host = ThemeHost {
                caller_client_id: Some(view.owner),
                ..host.clone()
            };
            view.catch_up(&host).await;
        }
    }

    /// [`Self::bring_default`], beside the call that chose it where the host runs tasks.
    async fn spread_default(&self, chosen_in: Option<switchy_uuid::Uuid>) {
        let services = self
            .activation_host
            .read()
            .ok()
            .and_then(|host| host.clone());
        let roots = self.roots.read().ok().and_then(|roots| roots.clone());
        let (Some(services), Some(roots)) = (services, roots) else {
            return;
        };
        let Ok(views) = self
            .views
            .lock()
            .map(|views| views.values().cloned().collect::<Vec<_>>())
        else {
            return;
        };
        if views.iter().all(|view| Some(view.owner) == chosen_in) {
            return;
        }
        let host = ThemeHost {
            services,
            caller_client_id: None,
            settings: roots.settings,
            connection: roots.connection,
            look: Overrides {
                unattended: true,
                ..Overrides::default()
            },
        };
        let work = Self::bring_default(views, host, chosen_in);
        match self.tasks.get() {
            Some(tasks) => drop(tasks.spawn_with_name("theme for all windows", work)),
            None => work.await,
        }
    }

    /// Make a look the one new windows start with.
    async fn make_default(
        &self,
        host: &ThemeHost,
        selection: ThemeSelection,
        Own { changes, effects }: Own,
    ) -> Result<(), String> {
        let default = Arc::clone(&self.default);
        host.blocking("theme-make-default", move |host| {
            let before = (looks::stored_changes(host), looks::stored_effects(host));
            looks::store_changes(host, &changes)?;
            if before.1 != effects
                && let Err(error) = looks::store_effects(host, effects)
            {
                looks::store_changes(host, &before.0)?;
                return Err(error);
            }
            let kept = default_snapshot(&default, host)
                .and_then(|now| select_default(&default, host, now.revision, selection));
            if let Err(error) = kept {
                looks::store_changes(host, &before.0)?;
                looks::store_effects(host, before.1)?;
                return Err(error);
            }
            Ok(())
        })
        .await?
    }

    /// A look from a caller that knows of no shaders: those stay.
    async fn with_kept_effects(
        &self,
        cx: &Call,
        selection: ThemeSelection,
        changes: Changes,
        draft: Option<Draft>,
    ) -> author::Result<Result<Look, String>> {
        let kept = AppearanceV3::window(self, cx).await?;
        Ok(kept.map(|kept| Look {
            selection,
            changes,
            draft,
            effects: kept.look.effects,
        }))
    }

    /// Border changes from a caller that does not know of the panes' colors: those stay.
    async fn with_kept_panes(
        &self,
        cx: &Call,
        changes: appearance_v1::BorderChanges,
    ) -> author::Result<Result<Changes, String>> {
        let kept = AppearanceV2::window(self, cx).await?;
        Ok(kept.map(|kept| Changes {
            focused: changes.focused,
            unfocused: changes.unfocused,
            zoomed: changes.zoomed,
            panes: kept.changes.panes,
        }))
    }

    /// Mount the panel on the attachment that keeps this instance.
    pub(super) fn mount_panel(&self, cx: &Activation) -> author::Result<()> {
        let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        else {
            return Ok(());
        };
        let (panel, work) =
            Shown::mount(&presentation, self.pending_restores.clone(), self.events());
        cx.spawn("appearance panel", work)?;
        match cx.host().map(|host| panel.follow_theme(&host)) {
            Ok(Ok(theme)) => cx.spawn("appearance panel colors", theme)?,
            Ok(Err(error)) => {
                switchy_log::warn!(%error, "the appearance panel shows its own colors");
            }
            Err(_) => {}
        }
        match cx.host().map(|host| panel.follow_installs(&host)) {
            Ok(Ok(installs)) => cx.spawn("appearance panel installs", installs)?,
            Ok(Err(error)) => {
                switchy_log::warn!(%error, "the panel does not notice installed themes");
            }
            Err(_) => {}
        }
        self.panel.set(presentation, panel);
        Ok(())
    }

    pub(super) async fn open_panel(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
        (prompt, actions): Ports,
        section: Option<Section>,
    ) -> author::Result<i32> {
        // The panel outlives this command, and with it the command's host.
        let context = context.clone();
        let opened = cx
            .blocking_entered("appearance-panel", move || {
                let route =
                    bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
                        .map_err(author::Error::unavailable)?;
                let inputs =
                    crate::PickerInputs::gather(&context).map_err(author::Error::failed)?;
                Ok::<_, author::Error>(Opened {
                    transport: crate::PickerTransport::Route(route),
                    inputs: Arc::new(inputs),
                    prompt,
                    actions,
                })
            })
            .await??;
        self.panel
            .with(|panel| panel.open(opened, section))
            .ok_or_else(|| author::Error::unavailable("the appearance panel is closed"))?;
        Ok(crate::EXIT_OK)
    }
}

/// Open the panel in the window a command line was typed in, or in the one it names.
pub(super) async fn open_in_window(cx: &Call, arguments: &[String]) -> author::Result<i32> {
    let mut client = None;
    let mut others = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let named = match argument.strip_prefix("--client") {
            Some("") => arguments.next().map(String::as_str),
            Some(rest) => rest.strip_prefix('='),
            None => {
                others.push(argument.clone());
                continue;
            }
        };
        let id = named.and_then(|named| named.parse::<Uuid>().ok());
        client = Some(id.ok_or_else(|| {
            author::Error::failed("--client takes the id of a window; see `bmux list-clients`")
        })?);
    }
    let pane = switchy_env::var("BMUX_PANE_ID").ok();
    let pane = pane.and_then(|pane| pane.parse().ok());
    let mut host = cx
        .host()
        .cloned()
        .ok_or_else(|| author::Error::unavailable("no bmux server is reachable"))?;
    let (plugin, command) = ("bmux.theme".to_owned(), "pick-theme".to_owned());
    clients_run_v1::client::run(&mut host, client, pane, plugin, command, others)
        .await
        .map_err(|error| author::Error::unavailable(panel::text_in_shell(error)))?
        .map_err(author::Error::failed)?;
    Ok(crate::EXIT_OK)
}

fn without_palette(entry: Entry) -> appearance_v1::Entry {
    appearance_v1::Entry {
        name: entry.name,
        description: entry.description,
        own: entry.own,
        animated: entry.animated,
        effects: entry.effects,
        colors: entry.colors,
        mode: entry.mode,
        borders: entry.borders,
    }
}

fn only_borders(changes: Changes) -> appearance_v1::BorderChanges {
    appearance_v1::BorderChanges {
        focused: changes.focused,
        unfocused: changes.unfocused,
        zoomed: changes.zoomed,
    }
}

/// Everything the gallery shows, for the window `view` belongs to.
fn gallery(
    host: &ThemeHost,
    settings: &crate::ThemePluginSettings,
    current: Snapshot,
    window_only: bool,
) -> Result<Gallery, String> {
    let catalog = packages::catalog(&host.connection);
    let show = |name: &str, description, own, selection: &ThemeSelection| {
        // Without the changes to borders: they are the same for every theme.
        resolve_live_selection(host, &catalog, selection, settings)
            .map(|theme| looks::entry(name, description, own, &theme))
    };
    let mut themes = Vec::with_capacity(catalog.len());
    for theme in &catalog {
        // A layer that only colors the input modes is no look.
        if theme.name == "mode-aware" {
            continue;
        }
        let own = looks::own_file(host, &theme.name).is_some();
        let selection = ThemeSelection::Preset {
            name: theme.name.clone(),
        };
        match show(
            &theme.name,
            theme.theme.description.as_ref(),
            own,
            &selection,
        ) {
            Ok(entry) => themes.push(entry),
            Err(error) => switchy_log::warn!(theme = %theme.name, %error, "theme not shown"),
        }
    }
    Ok(Gallery {
        themes,
        configured: show("", None, false, &ThemeSelection::Configured)?,
        favorites: looks::favorites(host),
        current,
        changes: host
            .look
            .borders
            .clone()
            .unwrap_or_else(|| looks::stored_changes(host)),
        window_only,
        reduced_motion: settings.reduced_motion,
    })
}

impl AppearanceV2 for ThemePlugin {
    async fn gallery(&self, cx: &Call) -> author::Result<Result<Gallery, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let current = view
            .state
            .current(&host)
            .await
            .map_err(author::Error::failed)?;
        let window_only = view.explicit.load(Ordering::Acquire);
        let settings = view
            .state
            .current_settings(&host)
            .map_err(author::Error::failed)?;
        let gallery = host
            .blocking("theme-gallery", move |host| {
                gallery(host, &settings, current, window_only)
            })
            .await
            .and_then(|gallery| gallery);
        view.publish().await;
        Ok(gallery)
    }

    async fn window(&self, cx: &Call) -> author::Result<Result<appearance_v2::Window, String>> {
        let window = AppearanceV3::window(self, cx).await?;
        Ok(window.map(|window| appearance_v2::Window {
            id: window.id,
            window_only: window.window_only,
            selection: window.look.selection,
            changes: window.look.changes,
        }))
    }

    async fn show(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
        changes: Changes,
        draft: Option<Draft>,
    ) -> author::Result<Result<(), String>> {
        match self
            .with_kept_effects(cx, selection, changes, draft)
            .await?
        {
            Ok(look) => AppearanceV3::show(self, cx, token, look).await,
            Err(error) => Ok(Err(error)),
        }
    }

    async fn keep(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
        changes: Changes,
        window_only: bool,
    ) -> author::Result<Result<Snapshot, String>> {
        match self.with_kept_effects(cx, selection, changes, None).await? {
            Ok(look) => AppearanceV3::keep(self, cx, token, look, window_only).await,
            Err(error) => Ok(Err(error)),
        }
    }
}

/// Where themes come from, and what shaders they bring.
fn origins(host: &ThemeHost, settings: &crate::ThemePluginSettings) -> Origins {
    let look = |theme: &str, plugins: &_| {
        let shaders = crate::shaders::of_theme(plugins);
        (!shaders.stack.is_empty()).then(|| appearance_origins_v1::Look {
            theme: theme.to_owned(),
            shaders,
        })
    };
    let catalog = packages::catalog(&host.connection);
    let configured = resolve_live_selection(host, &catalog, &ThemeSelection::Configured, settings)
        .ok()
        .and_then(|theme| look("", &theme.plugins));
    let themes = catalog
        .iter()
        .filter_map(|theme| look(&theme.name, &theme.theme.plugins));
    Origins {
        packages: packages::origins(&host.connection),
        looks: configured.into_iter().chain(themes).collect(),
    }
}

impl AppearanceOriginsV1 for ThemePlugin {
    async fn origins(&self, cx: &Call) -> author::Result<Result<Origins, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let settings = view
            .state
            .current_settings(&host)
            .map_err(author::Error::failed)?;
        Ok(host
            .blocking("theme-origins", move |host| origins(host, &settings))
            .await)
    }
}

fn check(look: &Look) -> Result<(), String> {
    looks::check_changes(&look.changes)?;
    looks::check_effects(look.effects.as_ref())
}

/// What all windows have that keep nothing of their own.
fn shared(host: &ThemeHost) -> (Changes, Option<Chosen>) {
    (looks::stored_changes(host), looks::stored_effects(host))
}

impl AppearanceV3 for ThemePlugin {
    async fn window(&self, cx: &Call) -> author::Result<Result<Window, String>> {
        let (view, host, _operation) = self.enter_control(cx).await?;
        let current = view
            .state
            .current(&host)
            .await
            .map_err(author::Error::failed)?;
        let own = host.look.borders.clone().zip(host.look.effects.clone());
        let own = own.map(|(changes, effects)| (changes, effects.chosen));
        let (changes, effects) = match own {
            Some(own) => own,
            None => host
                .blocking("theme-changes", shared)
                .await
                .map_err(author::Error::failed)?,
        };
        Ok(Ok(Window {
            id: view.owner.to_string(),
            window_only: view.explicit.load(Ordering::Acquire),
            look: Look {
                selection: current.selection,
                changes,
                draft: None,
                effects,
            },
        }))
    }

    async fn show(&self, cx: &Call, token: u64, look: Look) -> author::Result<Result<(), String>> {
        if let Err(error) = check(&look) {
            return Ok(Err(error));
        }
        let (view, mut host, _operation) = self.enter_control(cx).await?;
        host.look.borders = Some(look.changes);
        host.look.effects = Some(Choice {
            chosen: look.effects,
        });
        host.look.draft = look.draft;
        let shown = view
            .state
            .preview_theme(&host, token, &look.selection)
            .await;
        view.publish().await;
        Ok(shown)
    }

    async fn keep(
        &self,
        cx: &Call,
        token: u64,
        look: Look,
        window_only: bool,
    ) -> author::Result<Result<Snapshot, String>> {
        if let Err(error) = check(&look) {
            return Ok(Err(error));
        }
        let (view, mut host, operation) = self.enter_control(cx).await?;
        let own = Own {
            changes: look.changes,
            effects: look.effects,
        };
        host.look.borders = Some(own.changes.clone());
        host.look.effects = Some(Choice {
            chosen: own.effects.clone(),
        });
        let kept = view
            .state
            .confirm_preview(&host, token, look.selection.clone())
            .await;
        let result = match kept {
            Ok(snapshot) => {
                view.behind.store(false, Ordering::Release);
                let shared = if window_only {
                    Ok(false)
                } else {
                    self.make_default(&host, look.selection, own.clone())
                        .await
                        .map(|()| true)
                };
                let follows = matches!(shared, Ok(true));
                view.explicit.store(!follows, Ordering::Release);
                view.set_changes((!follows).then_some(own));
                shared.map(|_| snapshot).map_err(|error| {
                    format!("this window has it, but it could not be saved for the others: {error}")
                })
            }
            Err(error) => {
                view.catch_up(&host).await;
                Err(error)
            }
        };
        view.publish().await;
        drop(operation);
        if result.is_ok() && !window_only {
            self.spread_default(Some(view.owner)).await;
        }
        Ok(result)
    }
}

/// The looks without the colors of the panes, for a panel that does not know them.
impl AppearanceV1 for ThemePlugin {
    async fn gallery(&self, cx: &Call) -> author::Result<Result<appearance_v1::Gallery, String>> {
        let gallery = AppearanceV2::gallery(self, cx).await?;
        Ok(gallery.map(|gallery| appearance_v1::Gallery {
            themes: gallery.themes.into_iter().map(without_palette).collect(),
            configured: without_palette(gallery.configured),
            favorites: gallery.favorites,
            current: gallery.current,
            changes: only_borders(gallery.changes),
            window_only: gallery.window_only,
            reduced_motion: gallery.reduced_motion,
        }))
    }

    async fn window(&self, cx: &Call) -> author::Result<Result<appearance_v1::Window, String>> {
        let window = AppearanceV2::window(self, cx).await?;
        Ok(window.map(|window| appearance_v1::Window {
            id: window.id,
            window_only: window.window_only,
            selection: window.selection,
            changes: only_borders(window.changes),
        }))
    }

    async fn show(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
        changes: appearance_v1::BorderChanges,
        draft: Option<Draft>,
    ) -> author::Result<Result<(), String>> {
        match self.with_kept_panes(cx, changes).await? {
            Ok(changes) => AppearanceV2::show(self, cx, token, selection, changes, draft).await,
            Err(error) => Ok(Err(error)),
        }
    }

    async fn keep(
        &self,
        cx: &Call,
        token: u64,
        selection: ThemeSelection,
        changes: appearance_v1::BorderChanges,
        window_only: bool,
    ) -> author::Result<Result<Snapshot, String>> {
        match self.with_kept_panes(cx, changes).await? {
            Ok(changes) => {
                AppearanceV2::keep(self, cx, token, selection, changes, window_only).await
            }
            Err(error) => Ok(Err(error)),
        }
    }

    async fn set_favorite(
        &self,
        cx: &Call,
        name: String,
        favorite: bool,
    ) -> author::Result<Result<(), String>> {
        let host = self.host(cx)?;
        host.blocking("theme-favorite", move |host| {
            looks::set_favorite(host, &name, favorite)
        })
        .await
        .map_err(author::Error::failed)
    }

    async fn save_theme(
        &self,
        cx: &Call,
        name: String,
        draft: Draft,
        replace: bool,
    ) -> author::Result<Result<(), String>> {
        let host = self.host(cx)?;
        host.blocking("theme-save", move |host| {
            looks::save(host, &name, &draft, replace)
        })
        .await
        .map_err(author::Error::failed)
    }

    async fn delete_theme(&self, cx: &Call, name: String) -> author::Result<Result<(), String>> {
        let host = self.host(cx)?;
        let selected = |snapshot: &Snapshot| matches!(&snapshot.selection, ThemeSelection::Preset { name: used } if *used == name);
        // Taken first: a view's state is locked across what it does.
        let views = self
            .views
            .lock()
            .map(|views| views.values().cloned().collect::<Vec<_>>())
            .map_err(|_| author::Error::failed("theme view registry requires recovery"))?;
        for view in views {
            let live = view.state.selection.lock().await;
            if live.as_ref().is_some_and(|live| selected(&live.snapshot)) {
                return Ok(Err(format!("{name} is in use; choose another theme first")));
            }
        }
        let default = Arc::clone(&self.default);
        host.blocking("theme-delete", move |host| {
            let used = default_snapshot(&default, host)?.selection;
            if matches!(used, ThemeSelection::Preset { name: used } if used == name) {
                return Err(format!(
                    "{name} is what windows start with; choose another theme first"
                ));
            }
            looks::delete(host, &name)
        })
        .await
        .map_err(author::Error::failed)
    }
}
