//! Finding everything wrong with a configuration file.
//!
//! Loading stops at the first problem and says nothing of keys bmux does not know. This
//! reads on: each invalid setting is left out and the rest is checked again. Problems name
//! keys and what was expected, never a setting's value where it could be private.
use crate::{
    BmuxConfig, CompositionConfig, ConfigError, ConfigEvaluationContext, ConfigLoadOverrides,
    ConfigPaths, KeyBindingConfig, PRIMARY_LAYER, STARTUP_SNAPSHOT_MARKER,
    built_in_composition_profiles, canonical_profile_id, config_layers, engine,
    evaluate_auto_select_rule, file_layer, merged_raw_config_value_with_primary,
    parse_composition_config, removed_presentation_setting, resolve_composed_config_value,
};
use bmux_config_composition::{
    ConfigValue, DecodeDetail, DecodeFailure, Document, Layer, PathSegment, Requirement, SourceId,
    TomlCodec, UnknownKey,
};
use bmux_keybind::{RuntimeAction, parse_action};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What kind of problem a [`ConfigProblem`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigProblemKind {
    /// The text is not TOML.
    Syntax,
    /// bmux has no such key; loading ignores it.
    UnknownKey,
    /// The setting has the wrong type or a value bmux does not accept.
    Invalid,
}

/// One thing wrong with a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    pub kind: ConfigProblemKind,
    /// The key it is about; empty when it is about the whole file.
    pub path: Vec<String>,
    /// The one-based line in the file, when the file has the key.
    pub line: Option<usize>,
    pub message: String,
    /// Not this file but another layer has the wrong setting: another file, or a variable.
    pub elsewhere: bool,
}

impl std::fmt::Display for ConfigProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        if !self.path.is_empty() {
            write!(f, "{}: ", quoted_key(&self.path))?;
        }
        f.write_str(&self.message)?;
        if self.elsewhere {
            f.write_str(" (from another configuration file or variable)")?;
        }
        Ok(())
    }
}

/// What [`check_config_text`] found.
#[derive(Debug)]
pub struct ConfigCheck {
    /// In the order of the lines they are on.
    pub problems: Vec<ConfigProblem>,
    /// The configuration with defaults for what is wrong; `None` if the text is not TOML.
    pub config: Option<BmuxConfig>,
}

/// `path` as a dotted TOML key, with quotes where a part needs them.
#[must_use]
pub fn quoted_key<S: AsRef<str>>(path: &[S]) -> String {
    let bare = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    path.iter()
        .map(AsRef::as_ref)
        .map(|part| {
            if bare(part) {
                part.to_owned()
            } else {
                bmux_toml::Value::String(part.to_owned()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Everything wrong with `text` as the configuration file at `path`, loaded as that file is:
/// with the layers around it and the profile it selects.
///
/// Types and keys are those of this file alone, so a wrong setting shows also where another
/// layer covers it.
#[must_use]
pub fn check_config_text(
    path: &Path,
    text: &str,
    overrides: Option<&ConfigLoadOverrides>,
) -> ConfigCheck {
    let mut check = match Check::new(text) {
        Ok(check) => check,
        Err(problem) => {
            return ConfigCheck {
                problems: vec![problem],
                config: None,
            };
        }
    };
    check.file();
    let config = check.loaded(path, overrides);
    check.problems.sort_by_key(|problem| problem.line);
    ConfigCheck {
        problems: check.problems,
        config,
    }
}

/// Load the configuration at `path` as it would be if that file held `text`.
///
/// # Errors
/// Returns an error if loading that would fail.
pub fn load_config_text(
    path: &Path,
    text: &str,
    overrides: Option<&ConfigLoadOverrides>,
) -> crate::Result<BmuxConfig> {
    let raw = merged_raw_config_value_with_primary(path, Layer::Text(text.to_owned()), overrides)?;
    BmuxConfig::load_from_raw_value_with_resolution(raw, None).map(|(config, _)| config)
}

/// The problems of each file that the configuration at `paths` is loaded from, with
/// `overrides` around it.
///
/// The main file comes first, whether it exists or not. A file that cannot be read has that
/// as its problem.
#[must_use]
pub fn check_config_files(
    paths: &ConfigPaths,
    overrides: &ConfigLoadOverrides,
) -> Vec<(PathBuf, Vec<ConfigProblem>)> {
    let main = paths.config_file();
    let others: Vec<_> = config_layers(&main, file_layer(&main), Some(overrides))
        .into_iter()
        .filter_map(|(name, layer)| match layer {
            Layer::File { path, requirement } if name != PRIMARY_LAYER => {
                (requirement == Requirement::Required || switchy_fs::exists(&path)).then_some(path)
            }
            _ => None,
        })
        .map(|path| {
            let problems = read(&path).map_or_else(
                |problem| vec![problem],
                |text| match Check::new(&text) {
                    Ok(mut check) => {
                        check.file();
                        check.problems
                    }
                    Err(problem) => vec![problem],
                },
            );
            (path, problems)
        })
        .collect();
    let mut problems = if switchy_fs::exists(&main) {
        read(&main).map_or_else(
            |problem| vec![problem],
            |text| check_config_text(&main, &text, Some(overrides)).problems,
        )
    } else {
        check_config_text(&main, "", Some(overrides)).problems
    };
    // What another file is to blame for is said there, if it is known which.
    problems.retain(|problem| {
        !problem.elsewhere
            || !others
                .iter()
                .flat_map(|(_, problems)| problems)
                .any(|other| {
                    other.kind != ConfigProblemKind::UnknownKey && other.path == problem.path
                })
    });
    std::iter::once((main, problems)).chain(others).collect()
}

fn read(path: &Path) -> Result<String, ConfigProblem> {
    switchy_fs::sync::read_to_string(path).map_err(|error| ConfigProblem {
        kind: ConfigProblemKind::Invalid,
        path: Vec::new(),
        line: None,
        message: format!("cannot be read: {error}"),
        elsewhere: false,
    })
}

const NO_SUCH_PROFILE: &str = "there is no such profile";

/// Everything wrong with `value`, one file of a configuration, by itself: its types, and keys
/// bmux does not know. A line is for who has the text.
pub fn check_file_value(value: ConfigValue) -> Vec<ConfigProblem> {
    let mut check = Check {
        text: "",
        sound: value,
        problems: Vec::new(),
    };
    check.file();
    check.problems
}

struct Check<'t> {
    text: &'t str,
    /// The file's settings without those found invalid so far.
    sound: ConfigValue,
    problems: Vec<ConfigProblem>,
}

impl<'t> Check<'t> {
    fn new(text: &'t str) -> Result<Self, ConfigProblem> {
        let syntax = |line, message: String| ConfigProblem {
            kind: ConfigProblemKind::Syntax,
            path: Vec::new(),
            line,
            message,
            elsewhere: false,
        };
        let value: bmux_toml::Value = bmux_toml::from_str(text)
            .map_err(|error| syntax(error.line(), error.message().to_owned()))?;
        let sound = TomlCodec::from_toml(value).map_err(|error| syntax(None, error.to_string()))?;
        Ok(Self {
            text,
            sound,
            problems: Vec::new(),
        })
    }

    fn report(&mut self, kind: ConfigProblemKind, path: Vec<String>, message: String) {
        let keys: Vec<_> = path.iter().map(String::as_str).collect();
        self.problems.push(ConfigProblem {
            kind,
            line: bmux_toml::line_of(self.text, &keys),
            path,
            message,
            elsewhere: false,
        });
    }

    /// Report an invalid setting that this file does not have.
    fn report_elsewhere(&mut self, path: Vec<String>, message: String) {
        self.problems.push(ConfigProblem {
            kind: ConfigProblemKind::Invalid,
            path,
            line: None,
            message,
            elsewhere: true,
        });
    }

    /// The types and keys of this file alone.
    fn file(&mut self) {
        while let Some((path, message)) = removed_presentation_setting(&self.written(), &[]) {
            let removed = remove(&mut self.sound, &path);
            self.report(ConfigProblemKind::Invalid, path, message.to_owned());
            if !removed {
                break;
            }
        }
        // `[bmux]` says how a file is used as a local one, which a shared file may be too.
        self.decode::<BmuxConfig>(&[], &["composition", "bmux", STARTUP_SNAPSHOT_MARKER], true);
        self.decode::<CompositionConfig>(&["composition"], &[], false);
        let profiles = match get(&self.sound, &["composition", "profiles"]) {
            Some(ConfigValue::Table(profiles)) => profiles.keys().cloned().collect(),
            _ => Vec::new(),
        };
        for profile in profiles {
            self.decode::<BmuxConfig>(
                &["composition", "profiles", &profile, "patch"],
                &["bmux"],
                true,
            );
        }
    }

    /// Read the table at `prefix` as a `T`, over bmux's defaults if they apply there, and
    /// without the keys `except`.
    fn decode<T: DeserializeOwned>(&mut self, prefix: &[&str], except: &[&str], defaults: bool) {
        loop {
            let Some(ConfigValue::Table(table)) = get(&self.sound, prefix) else {
                return;
            };
            let mut table = table.clone();
            table.retain(|key, _| !except.contains(&key.as_str()));
            let mut value = ConfigValue::Table(table);
            if defaults {
                let Ok(mut base) = TomlCodec::from_serde(&BmuxConfig::default()) else {
                    return;
                };
                bmux_config_composition::merge_recursive_replace(&mut base, value);
                value = base;
            }
            let located = |path: &[PathSegment]| -> Vec<String> {
                let below = path.iter().map(|segment| match segment {
                    PathSegment::Key(key) => key.clone(),
                    PathSegment::Index(index) => index.to_string(),
                });
                prefix
                    .iter()
                    .map(ToString::to_string)
                    .chain(below)
                    .collect()
            };
            match Document::new(value, SourceId(0)).decode_with_unknown::<T>() {
                Ok((_, unknown)) => {
                    for UnknownKey { path, expected } in unknown {
                        let path = located(&path);
                        let message = unknown_message(&path, expected);
                        self.report(ConfigProblemKind::UnknownKey, path, message);
                    }
                    return;
                }
                Err(failure) => {
                    let DecodeFailure { path, detail, .. } = *failure;
                    let path = located(&path);
                    let removed = path.len() > prefix.len() && remove(&mut self.sound, &path);
                    self.report(ConfigProblemKind::Invalid, path, invalid_message(&detail));
                    if !removed {
                        return;
                    }
                }
            }
        }
    }

    /// The sound settings as TOML has them.
    fn written(&self) -> bmux_toml::Value {
        TomlCodec::to_toml(&self.sound).unwrap_or_else(|_| bmux_toml::Table::new().into())
    }

    /// What loading the sound settings with the layers around them refuses or repairs;
    /// returns the configuration with defaults for that.
    fn loaded(
        &mut self,
        path: &Path,
        overrides: Option<&ConfigLoadOverrides>,
    ) -> Option<BmuxConfig> {
        let mut value = self.composed(path, overrides)?;
        self.decodable(&mut value)?;
        let (flaws, sound) = flaws(value.clone())?;
        for Flaw { path, message, .. } in flaws {
            self.report_origins(&value, &path, &message);
        }
        let mut config: BmuxConfig = bmux_toml::from_value(sound).ok()?;
        config.interpolate_path_fields();
        Some(config)
    }

    /// The settings that result from all layers and the selected profile, without the
    /// selections in this file that cannot be followed.
    fn composed(
        &mut self,
        path: &Path,
        overrides: Option<&ConfigLoadOverrides>,
    ) -> Option<bmux_toml::Value> {
        let mut alone = false;
        let mut seen = BTreeSet::new();
        loop {
            let text = TomlCodec::encode(&self.sound).ok()?;
            // Undoing one problem must not bring back another.
            if !seen.insert((alone, text.clone())) {
                return None;
            }
            let layer = Layer::Text(text);
            let raw = if alone {
                engine::compose(vec![("file:0".to_owned(), layer)])
            } else {
                merged_raw_config_value_with_primary(path, layer, overrides)
            }
            .map(|raw| raw.unwrap_or_else(|| bmux_toml::Table::new().into()));
            let (raw, error) = match raw {
                Ok(raw) => match resolve_composed_config_value(&raw) {
                    Ok((value, _)) => return Some(value),
                    Err(error) => (Some(raw), error),
                },
                Err(error) => (None, error),
            };
            if raw.is_some_and(|raw| self.selection(&raw, &error)) {
                continue;
            }
            if alone {
                return None;
            }
            // Nothing in this file: say so, and go on without the other layers.
            let (path, message) = match error {
                ConfigError::InvalidValue { field, value } if value.ends_with("UnknownProfile") => {
                    (split(&field), NO_SUCH_PROFILE.to_owned())
                }
                ConfigError::InvalidValue { field, value } => (split(&field), value),
                error => (Vec::new(), error.to_string()),
            };
            self.report_elsewhere(path, message);
            alone = true;
        }
    }

    /// Report and undo what this file has to do with `error`, which following the selection
    /// of profiles in `raw` gave; whether anything changed.
    fn selection(&mut self, raw: &bmux_toml::Value, error: &ConfigError) -> bool {
        let ConfigError::InvalidValue { field, value } = error else {
            return false;
        };
        let (Some(merged), Some(own)) = (composition(raw), composition(&self.written())) else {
            return false;
        };
        let key = |parts: &[&str]| -> Vec<String> {
            std::iter::once("composition")
                .chain(parts.iter().copied())
                .map(str::to_owned)
                .collect()
        };
        if value.ends_with("UnknownProfile") {
            let missing = Profiles::of(&merged).missing();
            let selections = Self::selections(&own, &missing);
            // No profile can have an empty name, so there is no going on as if it did.
            let unnamed = |names: &[String]| names.iter().any(String::is_empty);
            if missing.contains("") && !selections.iter().any(|(_, names)| unnamed(names)) {
                return false;
            }
            for (path, names) in &selections {
                let message = if unnamed(names) {
                    remove(&mut self.sound, path);
                    "the name of a profile must not be empty".to_owned()
                } else {
                    NO_SUCH_PROFILE.to_owned()
                };
                self.report(ConfigProblemKind::Invalid, path.clone(), message);
            }
            if selections.is_empty() && !missing.is_empty() {
                self.report_elsewhere(key(&["active_profile"]), NO_SUCH_PROFILE.to_owned());
            }
            // Go on as if the others were there and empty.
            for name in missing.iter().filter(|name| !name.is_empty()) {
                let path = key(&["profiles", name]);
                insert(&mut self.sound, &path, ConfigValue::Table(BTreeMap::new()));
            }
            return !missing.is_empty();
        }
        let wrong: Vec<_> = if field == "composition.layer_order" {
            let here = !own.layer_order.is_empty() && own.layer_order == merged.layer_order;
            here.then(|| key(&["layer_order"])).into_iter().collect()
        } else {
            let profiles = Profiles::of(&merged);
            own.profiles
                .iter()
                .filter_map(|(name, profile)| {
                    let id = canonical_profile_id(name);
                    if id.is_empty() {
                        Some(key(&["profiles", name]))
                    } else if !profile.extends.is_empty() && profiles.extends_itself(&id) {
                        Some(key(&["profiles", name, "extends"]))
                    } else {
                        None
                    }
                })
                .collect()
        };
        for path in &wrong {
            remove(&mut self.sound, path);
            self.report(ConfigProblemKind::Invalid, path.clone(), value.clone());
        }
        !wrong.is_empty()
    }

    /// Where `own`, this file's `[composition]`, names profiles of `missing`, and which.
    fn selections(
        own: &CompositionConfig,
        missing: &BTreeSet<String>,
    ) -> Vec<(Vec<String>, Vec<String>)> {
        let of = |names: &mut dyn Iterator<Item = &str>| -> Vec<String> {
            names
                .map(canonical_profile_id)
                .filter(|name| missing.contains(name))
                .collect()
        };
        let mut layers = own
            .layer_order
            .iter()
            .filter_map(|layer| layer.strip_prefix("profile:"));
        let mut found = vec![
            (
                strings(&["composition", "active_profile"]),
                of(&mut own.active_profile.as_deref().into_iter()),
            ),
            (strings(&["composition", "layer_order"]), of(&mut layers)),
        ];
        for (index, rule) in own.auto_select.iter().enumerate() {
            found.push((
                strings(&["composition", "auto_select", &index.to_string(), "profile"]),
                of(&mut std::iter::once(rule.profile.as_str())),
            ));
        }
        for (name, profile) in &own.profiles {
            found.push((
                strings(&["composition", "profiles", name, "extends"]),
                of(&mut profile.extends.iter().map(String::as_str)),
            ));
        }
        found.retain(|(_, names)| !names.is_empty());
        found
    }

    /// Give `value` defaults where another layer has a wrong type; this file has none left.
    fn decodable(&mut self, value: &mut bmux_toml::Value) -> Option<()> {
        loop {
            let document = Document::new(TomlCodec::from_toml(value.clone()).ok()?, SourceId(0));
            let Err(failure) = document.decode_with_unknown::<BmuxConfig>() else {
                return Some(());
            };
            let DecodeFailure { path, detail, .. } = *failure;
            let path: Vec<_> = path
                .iter()
                .map_while(|segment| match segment {
                    PathSegment::Key(key) => Some(key.clone()),
                    PathSegment::Index(_) => None,
                })
                .collect();
            self.report_elsewhere(path.clone(), invalid_message(&detail));
            if !reset(value, &path) {
                return None;
            }
        }
    }

    /// Report the setting at `path` of the whole configuration `value` wherever this file has
    /// it: among its own settings or in a profile's.
    fn report_origins(&mut self, value: &bmux_toml::Value, path: &[String], message: &str) {
        let written = self.written();
        let profiles = ["composition", "profiles"]
            .iter()
            .try_fold(&written, |value, key| value.get(*key))
            .and_then(bmux_toml::Value::as_table)
            .into_iter()
            .flat_map(bmux_toml::Table::keys)
            .map(|name| strings(&["composition", "profiles", name, "patch"]));
        let effective = lookup(value, path);
        let origins: Vec<_> = std::iter::once(Vec::new())
            .chain(profiles)
            .map(|mut place| {
                place.extend(path.iter().cloned());
                place
            })
            .filter(|place| match (lookup(&written, place), effective) {
                // Tables are merged, so each may have the part that is wrong.
                (Some(own), Some(effective)) => own == effective || own.is_table(),
                (own, _) => own.is_some(),
            })
            .collect();
        if origins.is_empty() {
            self.report_elsewhere(path.to_vec(), message.to_owned());
        }
        for path in origins {
            self.report(ConfigProblemKind::Invalid, path, message.to_owned());
        }
    }
}

/// A setting of a whole configuration that has the right type and that bmux does not accept.
pub struct Flaw {
    pub path: Vec<String>,
    /// What is wrong, for the user who asks; it may name the value.
    pub message: String,
    /// What is wrong, for logs and screens.
    pub reason: &'static str,
}

/// What bmux does not accept of `value`, which is a whole configuration with only right types,
/// and `value` with defaults for that.
///
/// This is the one place that decides it, for `bmux config set` and `doctor` as well as for a
/// running process that is to take a changed file.
pub fn flaws(mut value: bmux_toml::Value) -> Option<(Vec<Flaw>, bmux_toml::Value)> {
    let config: BmuxConfig = bmux_toml::from_value(value.clone()).ok()?;
    let mut flaws = binding_flaws(&config.keybindings);
    for flaw in &flaws {
        unset(&mut value, &flaw.path);
    }
    let refused = |value: &bmux_toml::Value| {
        let config = bmux_toml::from_value::<BmuxConfig>(value.clone()).ok()?;
        match config.validate() {
            Err(ConfigError::InvalidValue { field, value }) => Some((field, value)),
            _ => None,
        }
    };
    let mut seen = BTreeSet::new();
    while let Some(problem) = refused(&value) {
        if !seen.insert(problem.clone()) {
            return None;
        }
        let (field, reason) = &problem;
        // These two speak of several settings together.
        let together: &[&[&str]] = match field.as_str() {
            "keybindings" => &[
                &["keybindings", "timeout_ms"],
                &["keybindings", "timeout_profile"],
                &["keybindings", "timeout_profiles"],
            ],
            "keybindings.modes" => &[&["keybindings", "initial_mode"], &["keybindings", "modes"]],
            _ => &[],
        };
        let together: Vec<_> = together.iter().map(|key| strings(key)).collect();
        let without = |keys: &[Vec<String>]| {
            let mut value = value.clone();
            for key in keys {
                reset(&mut value, key);
            }
            value
        };
        let to_blame = together
            .iter()
            .find(|key| refused(&without(std::slice::from_ref(*key))).as_ref() != Some(&problem));
        let (path, next) = match to_blame {
            Some(key) => (key.clone(), without(std::slice::from_ref(key))),
            None if together.is_empty() => {
                let path = split(field);
                let next = without(std::slice::from_ref(&path));
                (path, next)
            }
            None => (split(field), without(&together)),
        };
        let (message, reason) = if reason.parse::<f64>().is_ok() {
            (
                format!("{reason} is not accepted here"),
                "the value is out of range",
            )
        } else {
            (reason.clone(), "the value is not valid")
        };
        flaws.push(Flaw {
            path,
            message,
            reason,
        });
        value = next;
    }
    Some((flaws, value))
}

/// The key bindings that make no keymap: not a key, not an action, a mode that does not exist,
/// or the same keys twice; and a prefix that is not one key.
fn binding_flaws(keys: &KeyBindingConfig) -> Vec<Flaw> {
    let defaults = KeyBindingConfig::default();
    let is_mode = |id: &str| {
        keys.modes
            .keys()
            .any(|mode| mode.trim().eq_ignore_ascii_case(id.trim()))
    };
    let modes = keys.modes.iter().map(|(id, mode)| {
        let default = defaults.modes.get(id).map(|mode| &mode.bindings);
        (vec!["modes", id, "bindings"], &mode.bindings, default)
    });
    let tables = [
        (vec!["runtime"], &keys.runtime, Some(&defaults.runtime)),
        (vec!["global"], &keys.global, Some(&defaults.global)),
        (vec!["scroll"], &keys.scroll, Some(&defaults.scroll)),
    ];
    let mut flaws = Vec::new();
    let prefix = keys.prefix.trim();
    if !prefix.is_empty() && bmux_keyboard::parse_key_stroke(prefix).is_err() {
        let reason = "it is not a key";
        flaws.push(Flaw {
            path: strings(&["keybindings", "prefix"]),
            message: reason.to_owned(),
            reason,
        });
    }
    for (table, bindings, default) in tables.into_iter().chain(modes) {
        let mut flaw = |chord: &str, message: String, reason| {
            let mut path = strings(&["keybindings"]);
            path.extend(strings(&table));
            path.push(chord.to_owned());
            flaws.push(Flaw {
                path,
                message,
                reason,
            });
        };
        let is_default = |chord: &str| default.is_some_and(|table| table.contains_key(chord));
        let mut used = Vec::<(_, &str)>::new();
        // The user's own come last, so of two that are the same keys one of those is wrong.
        let (own, given): (Vec<_>, Vec<_>) =
            bindings.iter().partition(|(chord, _)| !is_default(chord));
        for (chord, action) in given.into_iter().chain(own) {
            match parse_action(action) {
                Err(error) => {
                    flaw(chord, error.to_string(), "the value is not an action");
                    continue;
                }
                Ok(RuntimeAction::EnterMode(mode)) if !is_mode(&mode) => {
                    let message = format!("it enters the mode '{mode}', which does not exist");
                    flaw(chord, message, "it enters a mode that does not exist");
                    continue;
                }
                Ok(_) => {}
            }
            let Ok(strokes) = bmux_keyboard::parse_key_chord(chord) else {
                let reason = "it is not a key or a sequence of keys";
                flaw(chord, reason.to_owned(), reason);
                continue;
            };
            if let Some((_, other)) = used.iter().find(|(used, _)| *used == strokes) {
                let message = format!("the same keys as `{other}`");
                flaw(chord, message, "the same keys are bound twice");
                continue;
            }
            used.push((strokes, chord));
        }
    }
    flaws
}

/// The profile whose prefix key a later profile of the same selection turns off, and that later
/// one, where neither the configuration's own settings nor another profile set one again.
///
/// # Errors
/// Returns an error if a layer of the configuration cannot be read.
pub fn cleared_prefix(
    path: &Path,
    overrides: &ConfigLoadOverrides,
) -> crate::Result<Option<(String, String)>> {
    let Some(raw) = crate::merged_raw_config_value_with_overrides(path, Some(overrides))? else {
        return Ok(None);
    };
    let place = strings(&["keybindings", "prefix"]);
    let Some(own) = composition(&raw).filter(|_| lookup(&raw, &place).is_none()) else {
        return Ok(None);
    };
    let mut prefixes = BTreeMap::new();
    for (name, profile) in built_in_composition_profiles().iter().chain(&own.profiles) {
        let settings = bmux_toml::Value::Table(profile.patch.clone());
        let prefix = lookup(&settings, &place)
            .and_then(bmux_toml::Value::as_str)
            .map(|prefix| prefix.trim().to_owned());
        prefixes.insert(canonical_profile_id(name), prefix);
    }
    let (mut set, mut cleared) = (None, None);
    for name in Profiles::of(&own).in_order() {
        match prefixes.get(&name).and_then(Option::as_deref) {
            Some("") => cleared = set.take().map(|set| (set, name)).or(cleared),
            Some(_) => (set, cleared) = (Some(name), None),
            None => {}
        }
    }
    Ok(cleared)
}

/// Which profiles a configuration selects, and which those extend.
struct Profiles {
    parents: BTreeMap<String, Vec<String>>,
    selected: Vec<String>,
}

impl Profiles {
    fn of(composition: &CompositionConfig) -> Self {
        let mut parents = BTreeMap::new();
        for (name, profile) in built_in_composition_profiles()
            .iter()
            .chain(&composition.profiles)
        {
            let extends = profile.extends.iter().map(|p| canonical_profile_id(p));
            parents.insert(canonical_profile_id(name), extends.collect());
        }
        let context = ConfigEvaluationContext::capture();
        let active = composition.active_profile.as_ref().or_else(|| {
            let mut rules = composition.auto_select.iter();
            rules
                .find(|rule| evaluate_auto_select_rule(rule, &context))
                .map(|rule| &rule.profile)
        });
        let selected = if composition.layer_order.is_empty() {
            active
                .into_iter()
                .map(|p| canonical_profile_id(p))
                .collect()
        } else {
            let layers = composition.layer_order.iter();
            layers
                .filter_map(|layer| layer.strip_prefix("profile:"))
                .filter_map(|name| match name {
                    "active" => active.map(String::as_str),
                    name => Some(name),
                })
                .map(canonical_profile_id)
                .collect()
        };
        Self { parents, selected }
    }

    /// The names that following `from` comes across.
    fn followed(&self, from: &[String]) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut open = from.to_vec();
        while let Some(name) = open.pop() {
            if found.insert(name.clone()) {
                open.extend(self.parents.get(&name).into_iter().flatten().cloned());
            }
        }
        found
    }

    /// The selected profiles, each after those it extends: the last one decides.
    fn in_order(&self) -> Vec<String> {
        fn visit(
            profiles: &Profiles,
            name: &String,
            open: &mut Vec<String>,
            all: &mut Vec<String>,
        ) {
            if open.contains(name) {
                return;
            }
            open.push(name.clone());
            for parent in profiles.parents.get(name).into_iter().flatten() {
                visit(profiles, parent, open, all);
            }
            open.pop();
            all.push(name.clone());
        }
        let mut all = Vec::new();
        for name in &self.selected {
            visit(self, name, &mut Vec::new(), &mut all);
        }
        all
    }

    /// The selected profiles, and those they extend, that do not exist.
    fn missing(&self) -> BTreeSet<String> {
        let mut names = self.followed(&self.selected);
        names.retain(|name| !self.parents.contains_key(name));
        names
    }

    fn extends_itself(&self, name: &str) -> bool {
        let parents = self.parents.get(name).map_or(&[][..], Vec::as_slice);
        self.followed(parents).contains(name)
    }
}

fn composition(value: &bmux_toml::Value) -> Option<CompositionConfig> {
    parse_composition_config(value.as_table()?).ok()
}

fn strings(path: &[&str]) -> Vec<String> {
    path.iter().map(|&part| part.to_owned()).collect()
}

fn lookup<'v>(value: &'v bmux_toml::Value, path: &[String]) -> Option<&'v bmux_toml::Value> {
    path.iter()
        .try_fold(value, |value, key| value.get(key.as_str()))
}

/// Give the setting at `path` its default; whether that changed anything.
fn reset(value: &mut bmux_toml::Value, path: &[String]) -> bool {
    let default = bmux_toml::to_value(&BmuxConfig::default()).ok();
    let default = default.as_ref().and_then(|value| lookup(value, path));
    let Some((name, tables)) = path.split_last() else {
        return false;
    };
    let table = tables
        .iter()
        .try_fold(value, |value, key| value.get_mut(key.as_str()))
        .and_then(bmux_toml::Value::as_table_mut);
    let Some(table) = table else {
        return false;
    };
    let old = match default {
        Some(default) => table.insert(name.clone(), default.clone()),
        None => table.remove(name),
    };
    old.as_ref() != default
}

/// Remove the setting at `path`.
fn unset(value: &mut bmux_toml::Value, path: &[String]) {
    let Some((name, tables)) = path.split_last() else {
        return;
    };
    let table = tables
        .iter()
        .try_fold(value, |value, key| value.get_mut(key.as_str()))
        .and_then(bmux_toml::Value::as_table_mut);
    if let Some(table) = table {
        table.remove(name);
    }
}

/// Put `new` at `path`, making the tables on the way.
fn insert(value: &mut ConfigValue, path: &[String], new: ConfigValue) {
    let Some((key, rest)) = path.split_first() else {
        *value = new;
        return;
    };
    if let ConfigValue::Table(table) = value {
        let empty = || ConfigValue::Table(BTreeMap::new());
        insert(table.entry(key.clone()).or_insert_with(empty), rest, new);
    }
}

fn split(field: &str) -> Vec<String> {
    field.split('.').map(str::to_owned).collect()
}

fn get<'v>(value: &'v ConfigValue, path: &[&str]) -> Option<&'v ConfigValue> {
    path.iter().try_fold(value, |value, key| match value {
        ConfigValue::Table(table) => table.get(*key),
        _ => None,
    })
}

/// Remove what `path` names, or the array around it; whether something was there.
fn remove<S: AsRef<str>>(value: &mut ConfigValue, path: &[S]) -> bool {
    let (Some((key, rest)), ConfigValue::Table(table)) = (path.split_first(), value) else {
        return false;
    };
    match table.get_mut(key.as_ref()) {
        Some(child @ ConfigValue::Table(_)) if !rest.is_empty() => remove(child, rest),
        Some(_) => table.remove(key.as_ref()).is_some(),
        None => false,
    }
}

fn invalid_message(detail: &DecodeDetail) -> String {
    match detail {
        DecodeDetail::InvalidType { expected }
        | DecodeDetail::InvalidValue { expected }
        | DecodeDetail::InvalidLength { expected } => {
            let expected = match expected.as_str() {
                "a sequence" => "a list like [\"a\", \"b\"]",
                "a map" => "a table",
                "a boolean" => "true or false",
                "u8" | "u16" | "u32" | "u64" | "usize" => "a whole number, not negative",
                "i8" | "i16" | "i32" | "i64" | "isize" => "a whole number",
                other if other.starts_with("struct ") => "a table",
                other => other,
            };
            format!("wrong type or value: expected {expected}")
        }
        DecodeDetail::UnknownVariant { expected } => {
            format!("unknown value: expected one of {}", expected.join(", "))
        }
        DecodeDetail::MissingField { field } => format!("`{field}` is missing"),
        DecodeDetail::UnknownField { field, expected } => {
            format!("unknown key `{field}`: expected {}", expected.join(", "))
        }
        _ => "is not valid here".to_owned(),
    }
}

fn unknown_message(path: &[String], expected: &[&str]) -> String {
    let (name, table) = path.split_last().expect("a key has a name");
    // Older versions wrote every setting into the main file when they saved one, so loading goes
    // on without them.
    if table.last().is_some_and(|table| table == "behavior")
        && ["protocol_trace_enabled", "protocol_trace_capacity"].contains(&name.as_str())
    {
        return "removed; it had no effect, so delete it".to_owned();
    }
    if let Some(similar) = closest(name, expected) {
        let mut path = table.to_vec();
        path.push(similar.to_owned());
        return format!("unknown key; did you mean `{}`?", quoted_key(&path));
    }
    let mut known = expected.to_vec();
    known.sort_unstable();
    format!("unknown key; known here: {}", known.join(", "))
}

/// The name of `names` that `name` is most likely a misspelling of.
fn closest<'n>(name: &str, names: &[&'n str]) -> Option<&'n str> {
    let limit = (name.chars().count() / 3).max(1);
    names
        .iter()
        .map(|candidate| (distance(&name.to_ascii_lowercase(), candidate), *candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min()
        .map(|(_, candidate)| candidate)
}

/// How many characters to insert, delete or replace to get from `a` to `b`.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<_> = b.chars().collect();
    let mut row: Vec<_> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let replaced = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str) -> Vec<String> {
        // Not the default file, so no other layer of this machine is read.
        check_config_text(Path::new("/nonexistent/bmux.toml"), text, None)
            .problems
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn sound_files_have_no_problems() {
        assert_eq!(check(""), [""; 0]);
        let defaults = bmux_toml::to_string_pretty(&BmuxConfig::default()).unwrap();
        assert_eq!(check(&defaults), [""; 0]);
        assert_eq!(
            check(
                "[composition]\nactive_profile = \"mine\"\n\
                 [composition.profiles.mine]\nextends = [\"vim\"]\n\
                 [composition.profiles.mine.patch.general]\nscrollback_limit = 5\n\
                 [plugins.settings.\"any.thing\"]\nx.y = 1\n\
                 [plugins.sources.\"a.b\"]\nsource = \"bundled\"\n\
                 [bmux.config]\ndefault_scope = \"all\"\n"
            ),
            [""; 0]
        );
    }

    #[test]
    fn every_problem_is_found_with_its_line() {
        assert_eq!(
            check(
                "[plugins]\ndisabled = \"[\\\"bmux.tabs\\\"]\"\n\
                 [behavour]\nx = 1\n\
                 [behavior.mouse]\nenabeld = true\nenabled = 1\n\
                 [general]\nscrollback_limit = 0\nserver_timeout = 0\n\
                 [keybindings.global]\n\"alt+z\" = \"abcdefé\"\n\
                 [composition.profiles.p.patch.general]\nserver_timeout = \"x\"\n"
            ),
            [
                "line 2: plugins.disabled: wrong type or value: expected a list like [\"a\", \"b\"]",
                "line 3: behavour: unknown key; did you mean `behavior`?",
                "line 6: behavior.mouse.enabeld: unknown key; did you mean `behavior.mouse.enabled`?",
                "line 7: behavior.mouse.enabled: wrong type or value: expected true or false",
                "line 9: general.scrollback_limit: 0 is not accepted here",
                "line 10: general.server_timeout: 0 is not accepted here",
                "line 12: keybindings.global.\"alt+z\": unknown keymap action 'abcdefé'",
                "line 14: composition.profiles.p.patch.general.server_timeout: wrong type or value: expected a whole number, not negative",
            ]
        );
    }

    #[test]
    fn key_bindings_that_make_no_keymap_are_problems() {
        assert_eq!(
            check(
                "[keybindings.global]\n\"hyperspace+q\" = \"quit\"\n\
                 \"alt+z\" = \"enter_mode nowhere\"\n\
                 \"alt+y\" = \"quit\"\n\"option+y\" = \"detach\"\n\
                 [keybindings.modes.normal.bindings]\n\"alt+x\" = \"nonsense\"\n"
            ),
            [
                "line 2: keybindings.global.\"hyperspace+q\": it is not a key or a sequence of keys",
                "line 3: keybindings.global.\"alt+z\": it enters the mode 'nowhere', which does not exist",
                "line 5: keybindings.global.\"option+y\": the same keys as `alt+y`",
                "line 7: keybindings.modes.normal.bindings.\"alt+x\": unknown keymap action 'nonsense'",
            ]
        );
    }

    #[test]
    fn another_name_of_a_default_key_is_no_problem() {
        let keys = "[keybindings.scroll]\n\"down\" = \"scroll_down_line\"\n\
                    \"up\" = \"scroll_up_line\"\n\"left\" = \"scroll_up_page\"\n";
        assert_eq!(check(keys), [""; 0]);
        assert_eq!(
            check(&format!("{keys}\"arrow_down\" = \"scroll_bottom\"\n")),
            ["line 2: keybindings.scroll.down: the same keys as `arrow_down`"]
        );
    }

    #[test]
    fn a_profile_that_turns_off_the_prefix_of_another_is_named() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let file = dir.path().join("bmux.toml");
        let cleared = |extends: &str, own: &str| {
            let text = format!(
                "{own}[composition]\nactive_profile = \"mine\"\n\
                 [composition.profiles.mine]\nextends = [{extends}]\n"
            );
            std::fs::write(&file, text).unwrap();
            cleared_prefix(&file, &ConfigLoadOverrides::default()).unwrap()
        };
        let both = Some(("tmux_compat".to_owned(), "zellij_compat".to_owned()));
        assert_eq!(cleared("\"tmux_compat\", \"zellij_compat\"", ""), both);
        assert_eq!(cleared("\"zellij_compat\", \"tmux_compat\"", ""), None);
        assert_eq!(cleared("\"zellij_compat\"", ""), None);
        let own = "[keybindings]\nprefix = \"ctrl+b\"\n";
        assert_eq!(cleared("\"tmux_compat\", \"zellij_compat\"", own), None);
    }

    #[test]
    fn a_prefix_is_one_key_or_empty() {
        for prefix in ["ctrl+b", "", " "] {
            let text = format!("[keybindings]\nprefix = \"{prefix}\"\n");
            assert_eq!(check(&text), [""; 0], "{prefix}");
        }
        for prefix in ["ctlr+b", "ctrl+b x"] {
            let text = format!("[keybindings]\nprefix = \"{prefix}\"\n");
            assert_eq!(
                check(&text),
                ["line 2: keybindings.prefix: it is not a key"],
                "{prefix}"
            );
        }
    }

    #[test]
    fn text_that_is_not_toml_names_its_line() {
        let problems = check("[general]\nshell = \n");
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("line 2: "), "{problems:?}");
    }

    #[test]
    fn a_removed_setting_says_what_replaced_it() {
        let problems = check("[status_bar]\nenabled = true\n");
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("line 1: status_bar: removed; "));
    }

    /// Older versions wrote them into the main file themselves, so they are in nobody's way.
    #[test]
    fn settings_that_did_nothing_are_ignored_and_reported() {
        let text = "[behavior]\nprotocol_trace_enabled = true\nprotocol_trace_capacity = 0\n\
                    exit_empty = true\n\
                    [composition.profiles.x.patch.behavior]\nprotocol_trace_enabled = true\n";
        let problems = check(text);
        let advice = "removed; it had no effect, so delete it";
        assert_eq!(
            problems,
            [
                format!("line 2: behavior.protocol_trace_enabled: {advice}"),
                format!("line 3: behavior.protocol_trace_capacity: {advice}"),
                format!(
                    "line 6: composition.profiles.x.patch.behavior.protocol_trace_enabled: {advice}"
                ),
            ]
        );
        let raw = bmux_toml::from_str(text).unwrap();
        let config = BmuxConfig::from_resolved_raw_value(raw).unwrap();
        assert!(config.behavior.exit_empty);
    }

    #[test]
    fn a_problem_does_not_hide_others() {
        // Each is one that loading stops at.
        for (selection, problem) in [
            (
                "active_profile = \"nobody\"\n",
                "line 2: composition.active_profile: there is no such profile",
            ),
            (
                "layer_order = [\"defaults\", \"profile:nobody\", \"config\"]\n",
                "line 2: composition.layer_order: there is no such profile",
            ),
            (
                "layer_order = [\"config\", \"profile:active\"]\n",
                "line 2: composition.layer_order: layer 'profile:active' requires \
                 composition.active_profile",
            ),
            (
                "auto_select = [{ profile = \"nobody\" }]\n",
                "line 2: composition.auto_select.0.profile: there is no such profile",
            ),
            (
                "active_profile = \"p\"\nprofiles.p.extends = [\"nobody\"]\n",
                "line 3: composition.profiles.p.extends: there is no such profile",
            ),
            (
                "active_profile = \"p\"\nprofiles.p.extends = [\"p\"]\n",
                "line 3: composition.profiles.p.extends: profile inheritance cycle detected",
            ),
            (
                "active_profile = \"\"\n",
                "line 2: composition.active_profile: the name of a profile must not be empty",
            ),
            (
                "active_profile = \" \"\n",
                "line 2: composition.active_profile: the name of a profile must not be empty",
            ),
            (
                "layer_order = [\"defaults\", \"profile:\", \"config\"]\n",
                "line 2: composition.layer_order: the name of a profile must not be empty",
            ),
            (
                "auto_select = [{}]\n",
                "line 2: composition.auto_select.0.profile: the name of a profile must not be \
                 empty",
            ),
            (
                "active_profile = \"p\"\nprofiles.p.extends = [\"\"]\n",
                "line 3: composition.profiles.p.extends: the name of a profile must not be empty",
            ),
            (
                "active_profile = \"vim\"\nprofiles.\"\".extends = [\"\"]\n",
                "line 3: composition.profiles.\"\": profile id must not be empty",
            ),
        ] {
            let text = format!("[composition]\n{selection}[general]\nscrollback_limit = 0\n");
            let line = text.lines().count();
            let hidden = format!("line {line}: general.scrollback_limit: 0 is not accepted here");
            assert_eq!(check(&text), [problem, &hidden], "{selection}");
        }
    }

    #[test]
    fn values_of_the_selected_profile_are_checked_at_their_place() {
        let text = "[composition]\nactive_profile = \"child\"\n\
             [composition.profiles.child]\nextends = [\"base\"]\n\
             [composition.profiles.base.patch.general]\n\
             scrollback_limit = 0\nserver_timeout = 0\n\
             [composition.profiles.base.patch.keybindings]\n\
             initial_mode = \"none\"\nglobal.\"alt+z\" = \"nonsense\"\n";
        let patch = "composition.profiles.base.patch";
        assert_eq!(
            check(text),
            [
                format!("line 6: {patch}.general.scrollback_limit: 0 is not accepted here"),
                format!("line 7: {patch}.general.server_timeout: 0 is not accepted here"),
                check(text)[2].clone(),
                format!(
                    "line 10: {patch}.keybindings.global.\"alt+z\": unknown keymap action 'nonsense'"
                ),
            ]
        );
        assert!(check(text)[2].starts_with(&format!("line 9: {patch}.keybindings.initial_mode: ")));
        // Not selected, not in the way.
        assert_eq!(check(&text.replace("\"child\"", "\"vim\"")), [""; 0]);
    }

    #[test]
    fn what_another_layer_has_wrong_hides_nothing_and_is_told_apart() {
        for other in [
            "[general]\nserver_timeout = 0\n",
            "[general]\nserver_timeout = \"x\"\n",
            "[status_bar]\nenabled = true\n",
            "[composition]\nactive_profile = \"\"\n",
            "[composition]\nactive_profile = \"nobody\"\n",
            "not toml",
        ] {
            let overrides = ConfigLoadOverrides {
                env_config_toml: Some(other.to_owned()),
                ..ConfigLoadOverrides::default()
            };
            let check = check_config_text(
                Path::new("/nonexistent/bmux.toml"),
                "[general]\nscrollback_limit = 0\n",
                Some(&overrides),
            );
            let found: Vec<_> = check
                .problems
                .iter()
                .map(|problem| (problem.elsewhere, problem.line))
                .collect();
            assert_eq!(
                found,
                [(true, None), (false, Some(2))],
                "{other}: {check:?}"
            );
        }
    }

    #[test]
    fn the_rest_of_a_wrong_configuration_is_there() {
        let text = "[general]\nscrollback_limit = 0\nserver_timeout = 7\n\
             [composition]\nactive_profile = \"nobody\"\n[plugins]\ndisabled = \"x\"\n";
        let check = check_config_text(Path::new("/nonexistent/bmux.toml"), text, None);
        assert_eq!(check.problems.len(), 3, "{check:?}");
        let config = check.config.unwrap();
        assert_eq!(config.general.server_timeout, 7);
        assert_eq!(
            config.general.scrollback_limit,
            BmuxConfig::default().general.scrollback_limit
        );
    }
}
