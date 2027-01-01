//! The looks of a window, on whatever server it is attached to.
//!
//! A server goes on when bmux is updated, so it may be older than the window. What it can do
//! goes on working there; the panel says so about the rest.

use bmux_ipc::ErrorCode;
use bmux_plugin_sdk::{TypedDispatchClientError, TypedServiceClientError};
use bmux_snapshot_plugin_api::snapshot_state;
use switchy_log::warn;

use super::{Look, wire};
use crate::control_contract::appearance_origins_v1::{self, Origins};
use crate::control_contract::appearance_v1::{self, client as first};
use crate::control_contract::appearance_v2::{Changes, Entry, Gallery, client as second};
use crate::control_contract::appearance_v3::{self, Window, client as third};
use crate::control_contract::theme_control_v1::{Snapshot, client as control};
use crate::presets::GALLERY;
use crate::{
    CONFIGURED_SELECTION, PickerControl, PickerInputs, ThemeSelection, looks, resolve_picker_value,
};

pub const OLDER: &str = "The bmux server is older than this window. Restart it to use this part.";
pub const RESTART: &str =
    "`bmux server stop` ends it and the programs in it. bmux starts it again.";
pub const RESTART_WITH_TABS: &str =
    "`bmux server stop` ends it and the programs in it. bmux starts it again, with your tabs.";

/// How to get a newer server. People stop theirs because of it, so it speaks of the tabs only
/// when the server says that it saves them, and nothing went wrong with it.
pub async fn restart(control: &mut PickerControl) -> &'static str {
    match snapshot_state::client::status(control).await {
        Ok(Ok(status))
            if status.enabled
                && status.last_write_epoch_ms.is_some()
                && status.last_restore_error.is_none() =>
        {
            RESTART_WITH_TABS
        }
        _ => RESTART,
    }
}

/// What to say when the gallery leaves out the themes that came after such a server.
pub const FEWER_THEMES: &str = "More themes are there once the older bmux server is restarted.";

/// What a server can do for the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Server {
    /// It tries and keeps themes (`theme-control-v1`).
    Themes,
    /// Borders, favorites and own themes too (`appearance-v1`).
    Borders,
    #[default]
    Whole,
}

impl Server {
    pub const fn has_borders(self) -> bool {
        !matches!(self, Self::Themes)
    }

    pub const fn is_whole(self) -> bool {
        matches!(self, Self::Whole)
    }
}

/// Whether a call failed because the server is from before there was such a service.
pub fn is_older(error: &TypedServiceClientError) -> bool {
    if error.is_service_absent() {
        return true;
    }
    match error {
        TypedServiceClientError::Dispatch(TypedDispatchClientError::Server { code, .. }) => {
            *code == ErrorCode::ServiceIncompatible
        }
        // A command line's host passes on what the server said in words.
        TypedServiceClientError::Dispatch(TypedDispatchClientError::Transport {
            details, ..
        }) => ["no checked BPDL provider", "no provider for service"]
            .iter()
            .any(|words| details.contains(words)),
        _ => false,
    }
}

/// What to say about an error.
// By value, for `map_err`.
#[allow(clippy::needless_pass_by_value)]
pub fn text(error: TypedServiceClientError) -> String {
    if is_older(&error) {
        warn!(%error, "the server is older than this window");
        OLDER.to_owned()
    } else {
        error.to_string()
    }
}

/// What a command line says about an error.
pub fn text_in_shell(error: TypedServiceClientError) -> String {
    let text = text(error);
    if text == OLDER {
        format!("{OLDER} {RESTART}")
    } else {
        text
    }
}

pub fn borders_only(changes: &Changes) -> appearance_v1::BorderChanges {
    appearance_v1::BorderChanges {
        focused: changes.focused.clone(),
        unfocused: changes.unfocused.clone(),
        zoomed: changes.zoomed.clone(),
    }
}

fn of_borders(changes: appearance_v1::BorderChanges) -> Changes {
    Changes {
        focused: changes.focused,
        unfocused: changes.unfocused,
        zoomed: changes.zoomed,
        panes: None,
    }
}

const fn plain(selection: ThemeSelection, changes: Changes) -> appearance_v3::Look {
    appearance_v3::Look {
        selection,
        changes,
        draft: None,
        effects: None,
    }
}

/// What the window has kept, and what its server can do.
pub async fn window(control: &mut PickerControl) -> Result<(Window, Server), String> {
    match third::window(control).await {
        Err(error) if is_older(&error) => {}
        window => return Ok((window.map_err(text)??, Server::Whole)),
    }
    match first::window(control).await {
        Err(error) if is_older(&error) => {}
        window => {
            let window = window.map_err(text)??;
            let look = plain(window.selection, of_borders(window.changes));
            let window = Window {
                id: window.id,
                window_only: window.window_only,
                look,
            };
            return Ok((window, Server::Borders));
        }
    }
    let now = control::current(control).await.map_err(text)?;
    // It does not tell windows apart: after a lost connection there is nothing to keep again.
    let window = Window {
        id: String::new(),
        window_only: false,
        look: plain(now.selection, Changes::default()),
    };
    Ok((window, Server::Themes))
}

pub async fn gallery(
    control: &mut PickerControl,
    server: Server,
    inputs: &PickerInputs,
) -> Result<Gallery, String> {
    match server {
        Server::Whole => second::gallery(control).await.map_err(text)?,
        Server::Borders => {
            let gallery = first::gallery(control).await.map_err(text)??;
            Ok(Gallery {
                themes: gallery.themes.into_iter().map(entry).collect(),
                configured: entry(gallery.configured),
                favorites: gallery.favorites,
                current: gallery.current,
                changes: of_borders(gallery.changes),
                window_only: gallery.window_only,
                reduced_motion: gallery.reduced_motion,
            })
        }
        Server::Themes => {
            let current = control::current(control).await.map_err(text)?;
            known_here(inputs, current)
        }
    }
}

/// Where the themes of the gallery come from; nothing from a server that does not say.
pub async fn origins(control: &mut PickerControl, server: Server) -> Origins {
    if !server.is_whole() {
        return Origins::default();
    }
    match appearance_origins_v1::client::origins(control).await {
        Ok(Ok(origins)) => return origins,
        Err(error) if is_older(&error) => {}
        failed => warn!(?failed, "the panel does not know where themes come from"),
    }
    Origins::default()
}

fn entry(entry: appearance_v1::Entry) -> Entry {
    Entry {
        name: entry.name,
        description: entry.description,
        own: entry.own,
        animated: entry.animated,
        effects: entry.effects,
        colors: entry.colors,
        palette: Vec::new(),
        mode: entry.mode,
        borders: entry.borders,
    }
}

/// Whether a bundled theme is newer than every server that has no gallery: such a server
/// cannot find it.
fn came_later(name: &str) -> bool {
    name == "retro" || GALLERY.iter().any(|(later, _)| *later == name)
}

/// The themes this window and its server know of, for a server that has no gallery.
fn known_here(inputs: &PickerInputs, current: Snapshot) -> Result<Gallery, String> {
    let show = |name: &str, description, value: &str| {
        let theme = resolve_picker_value(&inputs.catalog, value, &inputs.settings)?;
        Some(looks::entry(name, description, false, &theme))
    };
    let themes = inputs
        .catalog
        .iter()
        // A layer that only colors the input modes is no look.
        .filter(|theme| theme.name != "mode-aware" && !came_later(&theme.name))
        .filter_map(|theme| {
            let selection = ThemeSelection::Preset {
                name: theme.name.clone(),
            };
            let description = theme.theme.description.as_ref();
            show(&theme.name, description, &selection.picker_value())
        });
    Ok(Gallery {
        themes: themes.collect(),
        configured: show("", None, CONFIGURED_SELECTION)
            .ok_or("the configured theme is not known")?,
        favorites: Vec::new(),
        current,
        changes: Changes::default(),
        window_only: false,
        reduced_motion: inputs.settings.reduced_motion,
    })
}

/// Show a look in the window, as part of the preview `token`.
pub async fn show(
    control: &mut PickerControl,
    server: Server,
    token: u64,
    look: &Look,
) -> Result<(), String> {
    match server {
        Server::Whole => third::show(control, token, wire(look)).await,
        Server::Borders => {
            let changes = borders_only(&look.changes);
            first::show(
                control,
                token,
                look.selection(),
                changes,
                look.draft.clone(),
            )
            .await
        }
        Server::Themes if look.draft.is_some() => return Err(OLDER.to_owned()),
        Server::Themes => control::preview(control, token, look.selection()).await,
    }
    .map_err(text)?
}

/// End the preview and keep a look.
pub async fn keep(
    control: &mut PickerControl,
    server: Server,
    token: u64,
    look: &Look,
) -> Result<Result<(), String>, String> {
    let kept = match server {
        Server::Whole => third::keep(control, token, wire(look), look.window_only).await,
        Server::Borders => {
            let changes = borders_only(&look.changes);
            first::keep(control, token, look.selection(), changes, look.window_only).await
        }
        Server::Themes => control::confirm_preview(control, token, look.selection()).await,
    }
    .map_err(text)?;
    if server == Server::Themes && kept.is_ok() && !look.window_only {
        // The window has it already: only new ones would not.
        if let Err(error) = keep_for_new_windows(control, look).await {
            return Ok(Err(error));
        }
    }
    Ok(kept.map(|_| ()))
}

async fn keep_for_new_windows(control: &mut PickerControl, look: &Look) -> Result<(), String> {
    let now = control::current_default(control).await.map_err(text)?;
    control::select_default(control, now.revision, look.selection())
        .await
        .map_err(text)?
        .map(|_| ())
}
