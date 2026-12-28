//! Key bindings of one layer that a later layer binds under another name of the same keys.
//!
//! Tables are merged by the text of their keys, but `down` and `arrow_down` are one key. The
//! later layer's binding is the one that counts, as when both are written the same.
use bmux_config_composition::{ConfigValue, Document, MergePolicy, PathSegment, Result};
use std::collections::BTreeMap;

/// Overlay `incoming` on `base`, by the usual policy.
pub fn merge(base: &mut Document, incoming: Document) -> Result<()> {
    for removed in give_way(&mut base.value, &incoming.value) {
        let removed: Vec<_> = removed.into_iter().map(PathSegment::Key).collect();
        base.provenance
            .retain(|path, _| !path.starts_with(&removed));
    }
    base.merge(incoming, &MergePolicy::default())
}

/// Remove from `base` the bindings whose keys `incoming` binds under another name, and return
/// where they were. Two names of the same keys within `incoming` are left for the check to report.
pub fn give_way(base: &mut ConfigValue, incoming: &ConfigValue) -> Vec<Vec<String>> {
    let mut tables = ["runtime", "global", "scroll"]
        .map(|table| vec!["keybindings".to_owned(), table.to_owned()])
        .to_vec();
    if let Some(modes) = table(incoming, &["keybindings".to_owned(), "modes".to_owned()]) {
        tables.extend(modes.keys().map(|mode| {
            ["keybindings", "modes", mode, "bindings"]
                .map(str::to_owned)
                .to_vec()
        }));
    }
    let mut removed = Vec::new();
    for path in tables {
        let (Some(old), Some(new)) = (table_mut(base, &path), table(incoming, &path)) else {
            continue;
        };
        let rebound: Vec<_> = new
            .keys()
            .filter(|chord| !old.contains_key(*chord))
            .filter_map(|chord| bmux_keyboard::parse_key_chord(chord).ok())
            .collect();
        if rebound.is_empty() {
            continue;
        }
        old.retain(|chord, _| {
            let stays = new.contains_key(chord)
                || bmux_keyboard::parse_key_chord(chord)
                    .map_or(true, |strokes| !rebound.contains(&strokes));
            if !stays {
                let mut place = path.clone();
                place.push(chord.clone());
                removed.push(place);
            }
            stays
        });
    }
    removed
}

fn table<'v>(value: &'v ConfigValue, path: &[String]) -> Option<&'v BTreeMap<String, ConfigValue>> {
    let found = path.iter().try_fold(value, |value, key| match value {
        ConfigValue::Table(table) => table.get(key),
        _ => None,
    })?;
    match found {
        ConfigValue::Table(table) => Some(table),
        _ => None,
    }
}

fn table_mut<'v>(
    value: &'v mut ConfigValue,
    path: &[String],
) -> Option<&'v mut BTreeMap<String, ConfigValue>> {
    let found = path.iter().try_fold(value, |value, key| match value {
        ConfigValue::Table(table) => table.get_mut(key),
        _ => None,
    })?;
    match found {
        ConfigValue::Table(table) => Some(table),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::BmuxConfig;

    fn load(text: &str) -> BmuxConfig {
        let raw = bmux_toml::from_str(text).unwrap();
        BmuxConfig::load_from_raw_value_with_resolution(Some(raw), None)
            .unwrap()
            .0
    }

    #[test]
    fn another_name_of_a_default_key_replaces_the_default() {
        let text = "[keybindings.scroll]\n\"down\" = \"scroll_down_line\"\n\"esc\" = \"quit\"\n\
                    [keybindings.modes.normal.bindings]\n\"down\" = \"quit\"\n";
        let config = load(text);
        let scroll = &config.keybindings.scroll;
        assert_eq!(scroll["down"], "scroll_down_line");
        assert_eq!(scroll["esc"], "quit");
        assert!(!scroll.contains_key("arrow_down") && !scroll.contains_key("escape"));
        assert!(scroll.contains_key("arrow_up"), "others keep their default");
        let normal = &config.keybindings.modes["normal"].bindings;
        assert_eq!(normal["down"], "quit");
        assert!(!normal.contains_key("arrow_down"));

        // A whole configuration that is read again does not get the default back.
        let whole = bmux_toml::to_value(&config).unwrap();
        let again = BmuxConfig::from_resolved_raw_value(whole).unwrap();
        assert_eq!(&again.keybindings.scroll, scroll);
    }

    #[test]
    fn a_profile_gives_way_to_the_configuration_and_to_profiles_that_extend_it() {
        let config = load(
            "[composition]\nactive_profile = \"child\"\n\
             [composition.profiles.parent.patch.keybindings.global]\n\
             \"alt+left\" = \"quit\"\n\"alt+esc\" = \"quit\"\n\
             [composition.profiles.child]\nextends = [\"parent\"]\n\
             [composition.profiles.child.patch.keybindings.global]\n\
             \"alt+escape\" = \"detach\"\n\
             [keybindings.global]\n\"alt+arrow_left\" = \"detach\"\n",
        );
        let global = &config.keybindings.global;
        assert_eq!(global["alt+escape"], "detach");
        assert_eq!(global["alt+arrow_left"], "detach");
        assert!(!global.contains_key("alt+esc") && !global.contains_key("alt+left"));
    }
}
