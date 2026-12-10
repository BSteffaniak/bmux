//! Short display names from path segments.

use std::collections::BTreeMap;

/// Short labels: the fewest trailing segments that tell each path apart.
///
/// Each label is the shortest trailing run of segments of its path that no
/// other path shares, joined with `separator`: `eu/customers` and
/// `us/customers` for `silver/eu/customers` and `silver/us/customers`,
/// but just `revenue` for `gold/revenue`. A path that stays ambiguous even
/// in full (a duplicate) is shown in full.
#[must_use]
pub fn unique_suffix_labels<S: AsRef<str>>(paths: &[&[S]], separator: &str) -> Vec<String> {
    let suffix = |p: &[S], k: usize| {
        p[p.len().saturating_sub(k)..]
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<&str>>()
            .join(separator)
    };
    let mut depth = vec![1usize; paths.len()];
    loop {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (p, k) in paths.iter().zip(&depth) {
            *counts.entry(suffix(p, *k)).or_default() += 1;
        }
        let mut changed = false;
        for (p, k) in paths.iter().zip(depth.iter_mut()) {
            if counts[&suffix(p, *k)] > 1 && *k < p.len() {
                *k += 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    paths
        .iter()
        .zip(&depth)
        .map(|(p, k)| suffix(p, *k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_the_shortest_unique_suffix() {
        let paths: [&[&str]; 3] = [
            &["silver", "eu", "customers"],
            &["silver", "us", "customers"],
            &["gold", "revenue"],
        ];
        assert_eq!(
            unique_suffix_labels(&paths, "/"),
            ["eu/customers", "us/customers", "revenue"]
        );
    }

    #[test]
    fn duplicates_show_in_full_and_empty_paths_are_empty() {
        let paths: [&[String]; 3] = [
            &["a".to_owned(), "b".to_owned()],
            &["a".to_owned(), "b".to_owned()],
            &[],
        ];
        assert_eq!(unique_suffix_labels(&paths, "."), ["a.b", "a.b", ""]);
    }
}
