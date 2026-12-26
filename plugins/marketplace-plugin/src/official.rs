//! The repositories bmux ships with, as `repositories.toml` lists them.

use bmux_plugin_repository::{BuiltinRepository, RepositoryLocation};
use serde::Deserialize;

const SHIPPED: &str = include_str!("../repositories.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shipped {
    #[serde(default)]
    repository: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    location: String,
    /// A repository trusted without asking always names its key.
    key: String,
}

/// The repositories available without adding one.
#[must_use]
pub fn repositories() -> Vec<BuiltinRepository> {
    parse(SHIPPED).unwrap_or_else(|error| {
        switchy_log::error!(%error, "bmux was built with an invalid repositories.toml");
        Vec::new()
    })
}

fn parse(text: &str) -> Result<Vec<BuiltinRepository>, String> {
    let shipped: Shipped = bmux_toml::from_str(text).map_err(|error| error.to_string())?;
    let built_in = |entry: Entry| {
        let problem = |error: String| format!("{}: {error}", entry.location);
        Ok(BuiltinRepository {
            location: RepositoryLocation::parse(&entry.location)
                .map_err(|error| problem(error.to_string()))?,
            key: Some(
                entry
                    .key
                    .parse()
                    .map_err(|_| problem("`key` is not a public key".to_owned()))?,
            ),
        })
    };
    shipped.repository.into_iter().map(built_in).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_repositories_are_well_formed() {
        parse(SHIPPED).unwrap();
    }

    #[test]
    fn a_mistake_is_told_and_no_repository_is_fine() {
        assert_eq!(parse("").unwrap(), []);
        let key = "cdcec43b8faa048cc2e2d05332392835f52707698aaf54f9bcea7dc63793e61c";
        let entry = |location: &str, key: &str| {
            format!("[[repository]]\nlocation = \"{location}\"\nkey = \"{key}\"\n")
        };
        let two = entry("github:a/b", key) + &entry("https://plugins.example", key);
        assert_eq!(parse(&two).unwrap().len(), 2);
        for wrong in [
            entry("github:a/b", "cdcec"),
            entry("nowhere", key),
            "[[repository]]\nlocation = \"github:a/b\"\n".to_owned(),
            entry("github:a/b", key) + "keys = 1\n",
        ] {
            assert!(parse(&wrong).is_err(), "{wrong}");
        }
    }
}
