//! Which settings a running program takes, and which wait for its restart.
use crate::{ConfigValue, PathSegment, ValuePath};
use std::collections::{BTreeMap, BTreeSet};

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reload {
    /// In the running program.
    Live,
    /// The next time the program starts.
    Restart,
}
/// The [`Reload`] class of each setting, by path. A declaration holds for everything below its
/// path that has none of its own. What nothing declares needs a restart, so a setting nobody
/// thought about is reported rather than half applied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadRules(BTreeMap<ValuePath, Reload>);
impl ReloadRules {
    /// No declarations: everything needs a restart.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Declare the setting at the table keys `path`; an empty path declares the default.
    #[must_use]
    pub fn with(mut self, path: &[&str], reload: Reload) -> Self {
        self.declare(path, reload);
        self
    }
    /// Declare the setting at the table keys `path`, replacing an earlier declaration.
    pub fn declare(&mut self, path: &[&str], reload: Reload) {
        self.0.insert(keys(path), reload);
    }
    /// The class of the setting at `path`.
    #[must_use]
    pub fn class(&self, path: &[PathSegment]) -> Reload {
        (0..=path.len())
            .rev()
            .find_map(|len| self.0.get(&path[..len]))
            .copied()
            .unwrap_or(Reload::Restart)
    }
    /// Whether something below `path` has a declaration of its own.
    fn is_split(&self, path: &ValuePath) -> bool {
        self.0
            .range((
                std::ops::Bound::Excluded(path.clone()),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|(below, _)| below.starts_with(path))
    }
    /// `next`, but with the running value of every setting that needs a restart; and the paths
    /// where that kept a change back.
    #[must_use]
    pub fn hold(&self, running: &ConfigValue, next: &ConfigValue) -> (ConfigValue, Vec<ValuePath>) {
        let mut held = Vec::new();
        let value = self
            .hold_at(&mut Vec::new(), Some(running), Some(next), &mut held)
            .unwrap_or_else(|| ConfigValue::Table(BTreeMap::new()));
        (value, held)
    }
    fn hold_at(
        &self,
        path: &mut ValuePath,
        running: Option<&ConfigValue>,
        next: Option<&ConfigValue>,
        held: &mut Vec<ValuePath>,
    ) -> Option<ConfigValue> {
        if running == next {
            return next.cloned();
        }
        let empty = BTreeMap::new();
        if let (true, Some(old), Some(new)) = (
            self.is_split(path),
            table_or(running, &empty),
            table_or(next, &empty),
        ) {
            let mut out = BTreeMap::new();
            for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                path.push(PathSegment::Key(key.clone()));
                if let Some(value) = self.hold_at(path, old.get(key), new.get(key), held) {
                    out.insert(key.clone(), value);
                }
                path.pop();
            }
            return (next.is_some() || !out.is_empty()).then_some(ConfigValue::Table(out));
        }
        match self.class(path) {
            Reload::Live => next.cloned(),
            Reload::Restart => {
                held.push(path.clone());
                running.cloned()
            }
        }
    }
}
/// The table that `value` is, `empty` when it is absent, None when it is something else.
fn table_or<'v>(
    value: Option<&'v ConfigValue>,
    empty: &'v BTreeMap<String, ConfigValue>,
) -> Option<&'v BTreeMap<String, ConfigValue>> {
    match value {
        None => Some(empty),
        Some(ConfigValue::Table(table)) => Some(table),
        Some(_) => None,
    }
}
/// A path of table keys.
pub fn keys(path: &[&str]) -> ValuePath {
    path.iter()
        .map(|key| PathSegment::Key((*key).to_owned()))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TomlCodec, dotted};

    fn hold(rules: &ReloadRules, running: &str, next: &str) -> (String, Vec<String>) {
        let parse = |text| TomlCodec::parse(text).unwrap();
        let (value, held) = rules.hold(&parse(running), &parse(next));
        (
            TomlCodec::encode(&value).unwrap(),
            held.iter().map(|path| dotted(path)).collect(),
        )
    }

    #[test]
    fn restart_settings_keep_the_running_value() {
        let rules = ReloadRules::new()
            .with(&["ui"], Reload::Live)
            .with(&["ui", "gpu"], Reload::Restart)
            .with(&["plugins", "settings", "a.b"], Reload::Live);
        let (value, held) = hold(
            &rules,
            "port = 1\n[ui]\nsize = 1\ngpu = true\n[plugins.settings.\"a.b\"]\nx = 1\n[plugins.settings.c]\nx = 1\n",
            "port = 2\n[ui]\nsize = 2\n[plugins.settings.\"a.b\"]\nx = 2\n[plugins.settings.c]\nx = 2\n",
        );
        assert_eq!(
            value,
            "port = 1\n\n[plugins.settings.\"a.b\"]\nx = 2\n\n[plugins.settings.c]\nx = 1\n\n[ui]\ngpu = true\nsize = 2\n"
        );
        assert_eq!(held, ["plugins.settings.c", "port", "ui.gpu"]);
    }

    #[test]
    fn a_new_restart_setting_stays_absent_and_a_live_table_can_go() {
        let rules = ReloadRules::new()
            .with(&[], Reload::Live)
            .with(&["server", "port"], Reload::Restart);
        let (value, held) = hold(
            &rules,
            "[keys]\na = 1\n",
            "[server]\nport = 1\nname = 'x'\n",
        );
        assert_eq!(value, "[server]\nname = \"x\"\n");
        assert_eq!(held, ["server.port"]);
        // Taken back, nothing is held any more.
        let (value, held) = hold(&rules, &value, "");
        assert_eq!((value.as_str(), held.len()), ("", 0));
    }

    #[test]
    fn undeclared_needs_a_restart_and_a_changed_type_goes_as_a_whole() {
        let rules = ReloadRules::new().with(&["a", "b"], Reload::Live);
        assert_eq!(rules.class(&keys(&["x"])), Reload::Restart);
        let (value, held) = hold(&rules, "[a]\nb = 1\n", "a = 3\n");
        assert_eq!(value, "[a]\nb = 1\n");
        assert_eq!(held, ["a"]);
    }
}
