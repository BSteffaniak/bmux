//! Unique, sticky names for a set of endpoints.
//!
//! Each endpoint asks for a name (a label derived from its pane or command,
//! or one given with `expose`). Names already held keep their holder, so an
//! app keeps its URL while others come and go; a newcomer whose wish is taken
//! gets the first free `-2`, `-3`, ... suffix.
use crate::label::Label;
use std::collections::{BTreeMap, BTreeSet};

/// Assign a unique name to each `(key, wish)` in `requests`.
///
/// `held` maps names to the key holding them from an earlier assignment; a
/// key whose wish matches the name it held keeps it, ahead of every newcomer.
/// The result maps each requesting key to its name; inverted, it is the
/// `held` of the next assignment. A held name is kept only while its holder
/// still wishes for it (or for the name it is a suffixed form of); otherwise
/// it is free for anyone.
///
/// Requests are served in order after the holders, so the same requests give
/// the same names.
#[must_use]
pub fn assign<K: Ord + Clone>(
    requests: &[(K, Label)],
    held: &BTreeMap<Label, K>,
) -> BTreeMap<K, Label> {
    let mut taken = BTreeSet::new();
    let mut assigned = BTreeMap::new();
    for (key, wish) in requests {
        if let Some(holder) = held.get(wish)
            && holder == key
            && !assigned.contains_key(key)
            && taken.insert(wish.clone())
        {
            assigned.insert(key.clone(), wish.clone());
        }
        // Names held with a suffix (`api-2`) stay with their holder too.
        if !assigned.contains_key(key)
            && let Some((name, _)) = held
                .iter()
                .find(|(name, holder)| *holder == key && is_suffixed(name, wish))
            && taken.insert(name.clone())
        {
            assigned.insert(key.clone(), name.clone());
        }
    }
    for (key, wish) in requests {
        if assigned.contains_key(key) {
            continue;
        }
        // Ends: `taken` is finite, and every suffix is a different name.
        let mut name = wish.clone();
        let mut n = 1;
        while taken.contains(&name) {
            n += 1;
            name = wish.with_suffix(n);
        }
        taken.insert(name.clone());
        assigned.insert(key.clone(), name);
    }
    assigned
}

/// Whether `name` is `wish` with a `-<n>` suffix (n >= 2).
fn is_suffixed(name: &Label, wish: &Label) -> bool {
    (2..1000).any(|n| wish.with_suffix(n) == *name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(text: &str) -> Label {
        Label::new(text).unwrap()
    }

    fn names(assigned: &BTreeMap<u32, Label>) -> Vec<(u32, &str)> {
        assigned.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    #[test]
    fn collisions_get_suffixes_in_request_order() {
        let assigned = assign(
            &[
                (1, label("api")),
                (2, label("api")),
                (3, label("web")),
                (4, label("api")),
            ],
            &BTreeMap::new(),
        );
        assert_eq!(
            names(&assigned),
            [(1, "api"), (2, "api-2"), (3, "web"), (4, "api-3")]
        );
    }

    #[test]
    fn holders_keep_their_names_while_others_come_and_go() {
        let first = assign(&[(1, label("api")), (2, label("api"))], &BTreeMap::new());
        let held: BTreeMap<_, _> = first.iter().map(|(k, v)| (v.clone(), *k)).collect();
        // 1 goes away: 2 keeps `api-2` rather than moving to `api`, and a
        // newcomer takes the free `api`.
        let second = assign(&[(3, label("api")), (2, label("api"))], &held);
        assert_eq!(names(&second), [(2, "api-2"), (3, "api")]);
        // A newcomer never takes a name its holder still requests.
        let held: BTreeMap<_, _> = second.iter().map(|(k, v)| (v.clone(), *k)).collect();
        let third = assign(
            &[(4, label("api")), (2, label("api")), (3, label("api"))],
            &held,
        );
        assert_eq!(names(&third), [(2, "api-2"), (3, "api"), (4, "api-3")]);
    }

    #[test]
    fn a_changed_wish_releases_the_old_name() {
        let held = BTreeMap::from([(label("api"), 1)]);
        let assigned = assign(&[(1, label("web")), (2, label("api"))], &held);
        assert_eq!(names(&assigned), [(1, "web"), (2, "api")]);
    }
}
