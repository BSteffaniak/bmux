//! The repository bmux ships with.

use bmux_plugin_repository::BuiltinRepository;

/// The public key of the official repository, in hexadecimal. Its secret half
/// is only ever in the publisher's hands.
const KEY: Option<&str> = Some("cdcec43b8faa048cc2e2d05332392835f52707698aaf54f9bcea7dc63793e61c");

/// The official repository, as `bmux plugin repository add` would take it.
const LOCATION: &str = "github:BSteffaniak/bmux";

/// The repositories available without adding one.
#[must_use]
pub fn repositories() -> Vec<BuiltinRepository> {
    KEY.and_then(|key| shipped(LOCATION, key))
        .into_iter()
        .collect()
}

fn shipped(location: &str, key: &str) -> Option<BuiltinRepository> {
    Some(BuiltinRepository {
        location: bmux_plugin_repository::RepositoryLocation::parse(location).ok()?,
        key: Some(key.parse().ok()?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_repository_is_well_formed() {
        assert!(bmux_plugin_repository::RepositoryLocation::parse(LOCATION).is_ok());
        assert_eq!(repositories().len(), usize::from(KEY.is_some()));
    }
}
