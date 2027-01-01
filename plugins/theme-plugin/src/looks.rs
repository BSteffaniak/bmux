//! What makes a look besides the theme it is based on: changes to the borders, a theme still
//! being edited, and the user's theme files.

use std::path::PathBuf;

use bmux_appearance::{RuntimeAppearance, RuntimeContentBlendPatch, RuntimeTerminalColors};
use bmux_color::{Rgb, ensure_contrast, mix};
use bmux_plugin::HostRuntimeApi as _;
use bmux_plugin_sdk::{StorageGetRequest, StorageSetRequest, storage_key};
use bmux_terminal_protocol::DEFAULT_ANSI;
use bmux_toml::edit::Document;
use switchy_log::warn;

use crate::control_contract::appearance_v1::{Borders, Colors, Draft, Line, LineChange};
use crate::control_contract::appearance_v2::{Changes, Entry};
use crate::{
    ResolvedTheme, ThemeCatalogEntry, ThemeConfig, ThemeHost, ThemePluginSettings, ThemeSelection,
    bundled_theme_presets, presets, resolve_live_selection, resolve_theme_stack,
    upsert_theme_catalog_entry,
};
use bmux_shaders_plugin_api::shaders_chosen_v1::{Choice, Chosen};

const DECORATION: &str = "bmux.decoration";
/// As long as a name in the gallery may be.
const LONGEST_NAME: usize = 32;
/// The contrast that large or bold text needs.
const READABLE: f64 = 3.0;

/// What one invocation shows besides a selection.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    /// Instead of the border changes of all windows.
    pub borders: Option<Changes>,
    /// Instead of the shaders of all windows, also when nothing was chosen.
    pub effects: Option<Choice>,
    /// Instead of the theme it is named after.
    pub draft: Option<Draft>,
    /// The attachment did not ask for it: another window chose the look.
    pub unattended: bool,
}

/// The theme `selection` names, with the border changes on top.
pub fn resolve(
    host: &ThemeHost,
    catalog: &[ThemeCatalogEntry],
    selection: &ThemeSelection,
    settings: &ThemePluginSettings,
) -> Result<ResolvedTheme, String> {
    let mut theme = resolve_live_selection(host, catalog, selection, settings)?;
    let changes = host
        .look
        .borders
        .clone()
        .unwrap_or_else(|| stored_changes(host));
    change_borders(&mut theme, &changes);
    if changes.panes == Some(true) {
        theme.appearance.terminal = terminal_colors(&theme);
    }
    theme.effects = host
        .look
        .effects
        .as_ref()
        .map_or_else(|| stored_effects(host), |effects| effects.chosen.clone());
    make_modes_readable(&mut theme.appearance);
    Ok(theme)
}

/// No line at all, and nothing that is changed.
macro_rules! nothing {
    ($($record:ident { $($field:ident),+ })+) => {
        $(impl Default for $record {
            fn default() -> Self {
                Self { $($field: Default::default()),+ }
            }
        })+
    };
}

nothing! {
    Line { style, color, gradient_from, gradient_to, gradient_axis }
    LineChange { style, color, gradient_from, gradient_to, gradient_axis }
    Changes { focused, unfocused, zoomed, panes }
}

/// The least luminance of a light bar.
const LIGHT: f64 = 0.3;

/// The layer that colors the input modes is made for dark themes. Where its colors cannot be
/// read on the theme's light bar, take the bar's own, tinted. Dark bars keep what they have.
fn make_modes_readable(look: &mut RuntimeAppearance) {
    let color = |text: &String| Rgb::from_hex(text).ok();
    let (Some(bar), Some(text)) = (
        color(&look.status.background),
        color(&look.status.foreground),
    ) else {
        return;
    };
    if bar.relative_luminance() < LIGHT {
        return;
    }
    let own_text = look.terminal.is_empty();
    for mode in look.modes.values_mut() {
        // Panes that keep the terminal's own text mostly have a light one: over a wash of this
        // ground it would be lost.
        for effect in mode.content_effects.values_mut() {
            if own_text && effect.background_blend != RuntimeContentBlendPatch::default() {
                effect.enabled = Some(false);
            }
        }
        let status = &mut mode.status;
        let text = status.foreground.as_ref().and_then(color).unwrap_or(text);
        let sign = status.mode_indicator.as_ref().and_then(color);
        let mut under = status.background.as_ref().and_then(color).unwrap_or(bar);
        if text.contrast_ratio(under) < READABLE && text.contrast_ratio(bar) >= READABLE {
            under = sign.map_or(bar, |sign| mix(sign, bar, 0.12));
            status.background = Some(under.to_hex());
        }
        if let Some(sign) = sign.filter(|sign| sign.contrast_ratio(under) < READABLE) {
            status.mode_indicator = Some(ensure_contrast(sign, under, READABLE).to_hex());
        }
    }
}

/// What panes are drawn in for `theme` where a program chose no color itself.
fn terminal_colors(theme: &ResolvedTheme) -> RuntimeTerminalColors {
    let look = &theme.appearance;
    RuntimeTerminalColors {
        foreground: Some(look.foreground.clone()),
        background: Some(look.background.clone()),
        cursor: Some(look.cursor.clone()),
        selection_background: Some(look.selection_background.clone()),
        palette: palette(theme),
    }
}

/// The ANSI colors of the panes: those the theme writes; for a light one that writes none, the
/// usual ones as dark as its ground needs. A dark theme leaves the terminal's.
fn palette(theme: &ResolvedTheme) -> Vec<String> {
    let look = &theme.appearance;
    let written = &theme.palette;
    if written.len() == 16 && written.iter().all(|color| Rgb::from_hex(color).is_ok()) {
        return written.clone();
    }
    let color = |text: &String| Rgb::from_hex(text).ok();
    let (Some(ground), Some(text)) = (color(&look.background), color(&look.foreground)) else {
        return Vec::new();
    };
    if ground.relative_luminance() < LIGHT {
        return Vec::new();
    }
    DEFAULT_ANSI
        .iter()
        .enumerate()
        .map(|(index, [r, g, b])| {
            let color = match index {
                // The grays keep their order from black to white, all of them on this ground.
                0 => text,
                8 => mix(ground, text, 0.25),
                7 => mix(ground, text, 0.35),
                15 => mix(ground, text, 0.45),
                _ => Rgb::new(*r, *g, *b),
            };
            let least = if index < 8 { 4.5 } else { READABLE };
            ensure_contrast(color, ground, least).to_hex()
        })
        .collect()
}

/// The border changes of all windows.
pub fn stored_changes(host: &ThemeHost) -> Changes {
    read(host, storage_key!("border_changes"))
}

pub fn store_changes(host: &ThemeHost, changes: &Changes) -> Result<(), String> {
    write(host, storage_key!("border_changes"), changes)
}

pub fn stored_effects(host: &ThemeHost) -> Option<Chosen> {
    read::<Choice>(host, storage_key!("chosen_effects")).chosen
}

pub fn store_effects(host: &ThemeHost, effects: Option<Chosen>) -> Result<(), String> {
    let choice = Choice { chosen: effects };
    write(host, storage_key!("chosen_effects"), &choice)
}

/// More shaders than anybody stacks, and longer values than any parameter has.
const MOST_EFFECTS: usize = 32;
const LONGEST_VALUE: usize = 512;

/// Refuse what no panel asks for: it would be stored, and sent to every window.
pub fn check_effects(effects: Option<&Chosen>) -> Result<(), String> {
    let Some(effects) = effects else {
        return Ok(());
    };
    if effects.stack.len() > MOST_EFFECTS {
        return Err(format!("at most {MOST_EFFECTS} shaders can be chosen"));
    }
    let long = |text: &str| text.len() > LONGEST_VALUE;
    let too_long = effects.stack.iter().any(|one| {
        let shader = &one.shader;
        long(&shader.shader)
            || shader.params.len() > 128
            || shader
                .params
                .iter()
                .any(|(name, value)| long(name) || long(value))
            || [&shader.target, &shader.preset]
                .into_iter()
                .flatten()
                .any(|text| long(text))
    });
    if too_long {
        return Err("a shader's value is too long".to_owned());
    }
    Ok(())
}

pub fn favorites(host: &ThemeHost) -> Vec<String> {
    read(host, storage_key!("favorite_themes"))
}

pub fn set_favorite(host: &ThemeHost, name: &str, favorite: bool) -> Result<(), String> {
    let mut names = favorites(host);
    names.retain(|known| known != name);
    if favorite {
        names.push(name.to_owned());
        names.sort();
    }
    write(host, storage_key!("favorite_themes"), &names)
}

/// What is stored as `key`; the default when there is nothing or it cannot be read.
fn read<T: Default + serde::de::DeserializeOwned>(
    host: &ThemeHost,
    key: bmux_plugin_sdk::StorageKey,
) -> T {
    let stored = host
        .storage_get(&StorageGetRequest::new(key))
        .map_err(|error| error.to_string())
        .and_then(|stored| {
            stored
                .value
                .map(|bytes| serde_json::from_slice(&bytes))
                .transpose()
                .map_err(|error| error.to_string())
        });
    stored
        .inspect_err(|error| warn!(%error, "stored appearance is not used"))
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn write(
    host: &ThemeHost,
    key: bmux_plugin_sdk::StorageKey,
    value: &impl serde::Serialize,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    host.storage_set(&StorageSetRequest::new(key, bytes))
        .map_err(|error| error.to_string())
}

/// What is drawn for a theme that says nothing about borders.
fn plain_borders() -> Borders {
    let line = |color: &str| Line {
        style: "rounded".to_owned(),
        color: color.to_owned(),
        ..Line::default()
    };
    Borders {
        focused: line("#ffffff"),
        unfocused: line("#c0c0c0"),
        zoomed: line("#ffffff"),
    }
}

fn borders(theme: &ResolvedTheme) -> Borders {
    let Some(decoration) = theme.plugins.get(DECORATION) else {
        return plain_borders();
    };
    let line = |state: &str| {
        let text = |key: &str| {
            decoration
                .get(state)
                .and_then(|spec| spec.get(key))
                .and_then(bmux_toml::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        // The decoration plugin's defaults for what a theme leaves out.
        let or = |text: String, default: &str| {
            if text.is_empty() {
                default.to_owned()
            } else {
                text
            }
        };
        let (from, to) = (text("gradient_from"), text("gradient_to"));
        let gradient = Rgb::from_hex(&from).is_ok() && Rgb::from_hex(&to).is_ok();
        let gradient = |color| if gradient { color } else { String::new() };
        Line {
            style: or(text("style"), "single-line"),
            color: or(text("fg"), "#ffffff"),
            gradient_from: gradient(from),
            gradient_to: gradient(to),
            gradient_axis: or(text("gradient_axis"), "horizontal"),
        }
    };
    Borders {
        focused: line("focused"),
        unfocused: line("unfocused"),
        zoomed: line("zoomed"),
    }
}

/// The colors a draft can change, of `theme`.
fn colors(theme: &ResolvedTheme) -> Colors {
    let look = &theme.appearance;
    let borders = borders(theme);
    Colors {
        foreground: look.foreground.clone(),
        background: look.background.clone(),
        cursor: look.cursor.clone(),
        selection: look.selection_background.clone(),
        border: borders.focused.color,
        quiet_border: borders.unfocused.color,
        gradient_from: borders.focused.gradient_from,
        gradient_to: borders.focused.gradient_to,
        status_background: look.status.background.clone(),
        status_foreground: look.status.foreground.clone(),
        tab: look.status.active_window.clone(),
    }
}

/// `theme` as the gallery shows it.
pub fn entry(name: &str, description: Option<&String>, own: bool, theme: &ResolvedTheme) -> Entry {
    let decoration = theme.plugins.get(DECORATION);
    let has = |key: &str| {
        decoration
            .and_then(|table| table.get(key))
            .is_some_and(|value| match value {
                bmux_toml::Value::String(text) => !text.is_empty(),
                bmux_toml::Value::Table(table) => !table.is_empty(),
                _ => false,
            })
    };
    let mut look = theme.appearance.clone();
    make_modes_readable(&mut look);
    Entry {
        name: name.to_owned(),
        description: description.cloned().unwrap_or_default(),
        own,
        animated: has("script") || has("components"),
        effects: !theme.appearance.content_effects.is_empty()
            || theme.plugins.keys().any(|plugin| plugin != DECORATION),
        colors: colors(theme),
        palette: palette(theme),
        mode: look.for_mode("insert").status.mode_indicator,
        borders: borders(theme),
    }
}

fn change_borders(theme: &mut ResolvedTheme, changes: &Changes) {
    if *changes == Changes::default() {
        return;
    }
    // Changing one border must not turn the others into the decoration plugin's defaults.
    let plain = (!theme.plugins.contains_key(DECORATION)).then(plain_borders);
    let decoration = theme
        .plugins
        .entry(DECORATION.to_owned())
        .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
    let bmux_toml::Value::Table(decoration) = decoration else {
        return;
    };
    let plain = plain.as_ref();
    for (state, change, plain) in [
        ("focused", &changes.focused, plain.map(|all| &all.focused)),
        (
            "unfocused",
            &changes.unfocused,
            plain.map(|all| &all.unfocused),
        ),
        ("zoomed", &changes.zoomed, plain.map(|all| &all.zoomed)),
    ] {
        let spec = decoration
            .entry(state.to_owned())
            .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
        let bmux_toml::Value::Table(spec) = spec else {
            continue;
        };
        let mut set = |key: &str, value: Option<&String>| {
            if let Some(value) = value {
                spec.insert(key.to_owned(), bmux_toml::Value::String(value.clone()));
            }
        };
        let plain = |of: fn(&Line) -> &String| plain.map(of);
        set(
            "style",
            change.style.as_ref().or_else(|| plain(|line| &line.style)),
        );
        set(
            "fg",
            change.color.as_ref().or_else(|| plain(|line| &line.color)),
        );
        set("gradient_from", change.gradient_from.as_ref());
        set("gradient_to", change.gradient_to.as_ref());
        set("gradient_axis", change.gradient_axis.as_ref());
    }
}

/// Refuse changes that would draw something else than what they say.
pub fn check_changes(changes: &Changes) -> Result<(), String> {
    let check = |change: &LineChange| {
        for color in [&change.color, &change.gradient_from, &change.gradient_to]
            .into_iter()
            .flatten()
        {
            // No gradient is an empty one.
            if !color.is_empty() {
                Rgb::from_hex(color).map_err(|error| format!("{color}: {error}"))?;
            }
        }
        let long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > 32);
        if long(&change.style) || long(&change.gradient_axis) {
            return Err("unknown border style".to_owned());
        }
        Ok(())
    };
    check(&changes.focused)?;
    check(&changes.unfocused)?;
    check(&changes.zoomed)
}

/// The text of the theme `name` and, when it is the user's own, its file.
fn source(host: &ThemeHost, name: &str) -> Result<(String, Option<PathBuf>), String> {
    if let Some(path) = own_file(host, name) {
        let text = switchy_fs::sync::read_to_string(&path)
            .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
        return Ok((text, Some(path)));
    }
    if let Some(text) = crate::packages::text(&host.connection, name) {
        return Ok((text?, None));
    }
    let text = bundled(name)
        .or_else(|| (name == "default").then_some(""))
        .ok_or_else(|| format!("there is no theme {name}"))?;
    Ok((text.to_owned(), None))
}

fn bundled(name: &str) -> Option<&'static str> {
    bundled_theme_presets()
        .iter()
        .chain(presets::GALLERY)
        .find_map(|(known, text)| (*known == name).then_some(*text))
}

/// The user's file for the theme `name`: the first one, as the catalog takes it.
pub fn own_file(host: &ThemeHost, name: &str) -> Option<PathBuf> {
    // Names come from clients; none may lead out of the folder.
    check_name(name).ok()?;
    host.connection
        .config_dir_candidate_paths()
        .iter()
        .map(|folder| folder.join("themes").join(format!("{name}.toml")))
        .find(|path| switchy_fs::sync::metadata(path).is_ok_and(|found| found.is_file()))
}

/// Whether `name` can be that of a theme file on every system.
fn check_name(name: &str) -> Result<(), String> {
    let letters = name
        .chars()
        .all(|letter| letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_' | ' ' | '.'));
    let ends = |letter: Option<char>| letter.is_some_and(|letter| letter.is_ascii_alphanumeric());
    if letters
        && name.len() <= LONGEST_NAME
        && ends(name.chars().next())
        && ends(name.chars().next_back())
    {
        Ok(())
    } else {
        Err(format!(
            "a name has up to {LONGEST_NAME} letters, digits, dashes and spaces"
        ))
    }
}

/// `theme` with nothing of the configuration.
fn alone(theme: ThemeConfig) -> Result<ResolvedTheme, String> {
    let name = theme.name.clone();
    let catalog = [ThemeCatalogEntry {
        name: name.clone(),
        theme,
    }];
    resolve_theme_stack(&catalog, &[name]).ok_or_else(|| "the theme cannot be shown".to_owned())
}

const FOCUSED: [&str; 3] = ["plugins", DECORATION, "focused"];
const UNFOCUSED: [&str; 3] = ["plugins", DECORATION, "unfocused"];

/// Each color, whether a theme may leave it out, and where themes write it.
fn written(colors: &Colors) -> [(&String, bool, Vec<Vec<&'static str>>); 11] {
    let border = |state: [&'static str; 3], key| vec![state[0], state[1], state[2], key];
    let status = |key| vec![vec!["status", key]];
    [
        (&colors.foreground, false, vec![vec!["foreground"]]),
        (&colors.background, false, vec![vec!["background"]]),
        (&colors.cursor, false, vec![vec!["cursor"]]),
        (&colors.selection, false, vec![vec!["selection_background"]]),
        (
            &colors.border,
            false,
            vec![vec!["border", "active"], border(FOCUSED, "fg")],
        ),
        (
            &colors.quiet_border,
            false,
            vec![vec!["border", "inactive"], border(UNFOCUSED, "fg")],
        ),
        (
            &colors.gradient_from,
            true,
            vec![border(FOCUSED, "gradient_from")],
        ),
        (
            &colors.gradient_to,
            true,
            vec![border(FOCUSED, "gradient_to")],
        ),
        (&colors.status_background, false, status("background")),
        (&colors.status_foreground, false, status("foreground")),
        (&colors.tab, false, status("active_window")),
    ]
}

/// The text of the theme `draft` is about, with its colors. What did not change stays as it is
/// written there, comments included.
fn drafted(host: &ThemeHost, draft: &Draft, name: &str) -> Result<String, String> {
    let (text, _) = source(host, &draft.name)?;
    let mut document: Document = text
        .parse()
        .map_err(|error| format!("{} cannot be read: {error}", draft.name))?;
    let config = bmux_toml::from_str::<ThemeConfig>(&text).map_err(|error| error.to_string())?;
    let now = alone(config)?;
    let bare = !now.plugins.contains_key(DECORATION);
    let old = colors(&now);
    let new = &draft.colors;
    let mut set = |path: &[&str], value: &str| {
        document
            .set(path, value.into())
            .map_err(|_| format!("{} is not a table", path.join(".")))
    };
    let mut changed_border = false;
    for ((old, _, paths), (new, optional, _)) in written(&old).into_iter().zip(written(new)) {
        if !(optional && new.is_empty()) {
            Rgb::from_hex(new).map_err(|error| format!("{new}: {error}"))?;
        }
        if old != new {
            for path in paths {
                changed_border |= path.contains(&DECORATION);
                set(&path, new)?;
            }
        }
    }
    if bare && changed_border {
        let plain = plain_borders();
        for (table, line, color) in [
            (FOCUSED, &plain.focused, &new.border),
            (UNFOCUSED, &plain.unfocused, &new.quiet_border),
        ] {
            let [plugins, decoration, state] = table;
            set(&[plugins, decoration, state, "style"], &line.style)?;
            set(&[plugins, decoration, state, "fg"], color)?;
        }
    }
    if name != draft.name {
        set(&["name"], name)?;
    }
    Ok(document.to_string())
}

/// Show `draft` in `catalog` instead of the theme it is about.
pub fn apply_draft(
    host: &ThemeHost,
    catalog: &mut Vec<ThemeCatalogEntry>,
    draft: &Draft,
) -> Result<(), String> {
    let text = drafted(host, draft, &draft.name)?;
    let theme = bmux_toml::from_str::<ThemeConfig>(&text).map_err(|error| error.to_string())?;
    upsert_theme_catalog_entry(catalog, draft.name.clone(), theme);
    Ok(())
}

/// Write `draft` to the user's themes as `name`.
pub fn save(host: &ThemeHost, name: &str, draft: &Draft, replace: bool) -> Result<(), String> {
    check_name(name)?;
    let old = own_file(host, name);
    if old.is_none() && (name == "default" || bundled(name).is_some()) {
        return Err(format!("{name} comes with bmux; choose another name"));
    }
    if old.is_some() && !replace {
        return Err(format!("there is a theme {name} already"));
    }
    let text = drafted(host, draft, name)?;
    let path = match old {
        Some(path) => path,
        None => host
            .connection
            .config_dir_candidate_paths()
            .first()
            .ok_or("there is no configuration folder")?
            .join("themes")
            .join(format!("{name}.toml")),
    };
    bmux_config::update_file(&path, |_| Ok::<_, std::io::Error>(text.clone()))
        .map_err(|error| error.to_string())
}

pub fn delete(host: &ThemeHost, name: &str) -> Result<(), String> {
    let path = own_file(host, name).ok_or_else(|| format!("{name} is not one of your themes"))?;
    switchy_fs::sync::remove_file(&path)
        .map_err(|error| format!("{} cannot be deleted: {error}", path.display()))?;
    set_favorite(host, name, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(text: &str) -> ResolvedTheme {
        let config = bmux_toml::from_str::<ThemeConfig>(text).expect("theme");
        alone(config).expect("resolved")
    }

    #[test]
    fn names_stay_in_the_themes_folder() {
        for good in ["mine", "My look 2", "a", "night.v2"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "..", "a/b", "a\\b", " a", "a.", "caf\u{e9}", "c:x"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert!(check_name(&"a".repeat(33)).is_err());
    }

    #[test]
    fn a_border_change_replaces_only_what_it_names() {
        let mut theme = resolved(bundled("cyberpunk").expect("bundled"));
        let before = borders(&theme);
        let changes = Changes {
            focused: LineChange {
                style: Some("double".to_owned()),
                gradient_to: Some("#00ff00".to_owned()),
                ..LineChange::default()
            },
            ..Changes::default()
        };
        change_borders(&mut theme, &changes);
        let after = borders(&theme);
        assert_eq!(after.focused.style, "double");
        assert_eq!(after.focused.gradient_from, before.focused.gradient_from);
        assert_eq!(after.focused.gradient_to, "#00ff00");
        assert_eq!(after.unfocused, before.unfocused);
        assert_eq!(after.zoomed, before.zoomed);
    }

    #[test]
    fn a_theme_without_borders_keeps_the_plain_ones_it_shows() {
        let mut theme = resolved("");
        let changes = Changes {
            focused: LineChange {
                style: Some("thick".to_owned()),
                ..LineChange::default()
            },
            ..Changes::default()
        };
        change_borders(&mut theme, &changes);
        let after = borders(&theme);
        assert_eq!(after.focused.style, "thick");
        assert_eq!(after.focused.color, "#ffffff");
        assert_eq!(after.unfocused.style, "rounded");
        assert_eq!(after.unfocused.color, plain_borders().unfocused.color);
    }

    #[test]
    fn the_gallery_marks_what_moves() {
        let shown = |name| {
            entry(
                name,
                None,
                false,
                &resolved(bundled(name).expect("bundled")),
            )
        };
        assert!(shown("rainbow-snake").animated);
        assert!(shown("performance").animated);
        assert!(!shown("aurora").animated && !shown("aurora").effects);
        assert_eq!(shown("aurora").borders.focused.gradient_axis, "diagonal");
        assert_eq!(shown("paper").borders.focused.gradient_from, "");
    }

    #[test]
    fn input_modes_can_be_read_in_light_themes_and_stay_as_they_are_in_dark_ones() {
        let with_modes = |name: &str| {
            let catalog = crate::load_theme_catalog(&[]);
            resolve_theme_stack(&catalog, &crate::base_theme_stack(name))
                .expect("theme")
                .appearance
        };
        for (name, _) in crate::bundled_theme_presets() {
            let mut look = with_modes(name);
            let before = look.clone();
            make_modes_readable(&mut look);
            assert_eq!(look, before, "{name}");
        }
        for (name, text) in presets::GALLERY {
            let mut look = with_modes(name);
            let before = look.clone();
            make_modes_readable(&mut look);
            let dark = bmux_toml::from_str::<ThemeConfig>(text)
                .expect("theme")
                .background
                .and_then(|color| Rgb::from_hex(&color).ok())
                .is_some_and(|color| color.relative_luminance() < 0.3);
            if dark {
                assert_eq!(look, before, "{name}");
            }
            for mode in look.modes.keys() {
                let status = look.for_mode(mode).status;
                let color = |text: &str| Rgb::from_hex(text).expect("color");
                let bar = color(&status.background);
                for text in [&status.foreground, &status.mode_indicator] {
                    let ratio = color(text).contrast_ratio(bar);
                    assert!(ratio >= READABLE - 0.05, "{name}, {mode}: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn colors_that_are_none_are_refused() {
        let change = |color: &str| Changes {
            zoomed: LineChange {
                color: Some(color.to_owned()),
                ..LineChange::default()
            },
            ..Changes::default()
        };
        assert!(check_changes(&change("#12345")).is_err());
        assert!(check_changes(&change("#123456")).is_ok());
        assert!(check_changes(&change("")).is_ok());
    }
}
