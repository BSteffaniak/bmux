//! Version order. Parsing and requirement matching are `bmux_plugin`'s.

use std::cmp::Ordering;

use bmux_plugin::dependency_version::{Version, VersionReq};

/// Semantic version precedence of two versions [`is_valid`] accepts; build
/// metadata does not take part.
pub fn compare(left: &str, right: &str) -> Ordering {
    let (left_core, left_pre) = split(left);
    let (right_core, right_pre) = split(right);
    left_core.cmp(&right_core).then_with(|| {
        // A release is newer than its pre-releases.
        match (left_pre, right_pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => compare_pre(left, right),
        }
    })
}

fn split(version: &str) -> ([u64; 3], Option<&str>) {
    let version = version.split_once('+').map_or(version, |(rest, _)| rest);
    let (core, pre) = version
        .split_once('-')
        .map_or((version, None), |(core, pre)| (core, Some(pre)));
    let mut numbers = [0; 3];
    for (number, text) in numbers.iter_mut().zip(core.split('.')) {
        *number = text.parse().unwrap_or(0);
    }
    (numbers, pre)
}

fn compare_pre(left: &str, right: &str) -> Ordering {
    let numeric = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    let mut left = left.split('.');
    let mut right = right.split('.');
    loop {
        let order = match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(left), Some(right)) => match (numeric(left), numeric(right)) {
                // No leading zeros, so a longer number is larger.
                (true, true) => left.len().cmp(&right.len()).then_with(|| left.cmp(right)),
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => left.cmp(right),
            },
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

pub fn is_valid(version: &str) -> bool {
    version.len() <= 128 && Version::parse(version).is_ok()
}

pub fn is_valid_requirement(requirement: &str) -> bool {
    requirement.len() <= 256 && VersionReq::parse(requirement).is_ok()
}

/// Whether `version` satisfies `requirement`; an invalid one never does.
pub fn satisfies(version: &str, requirement: &str) -> bool {
    Version::parse(version).is_ok_and(|version| {
        VersionReq::parse(requirement).is_ok_and(|requirement| requirement.matches(&version))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_by_semantic_precedence() {
        // The order semver.org gives, with a few more.
        let ordered = [
            "0.9.10",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.2.0",
            "1.10.0",
        ];
        for (index, left) in ordered.iter().enumerate() {
            for (other, right) in ordered.iter().enumerate() {
                assert_eq!(compare(left, right), index.cmp(&other), "{left} {right}");
            }
        }
        assert_eq!(compare("1.0.0+a", "1.0.0+b"), Ordering::Equal);
    }
}
