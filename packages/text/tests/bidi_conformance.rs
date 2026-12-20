//! UAX #9 conformance: the vendored `BidiTest.txt` and `BidiCharacterTest.txt` (Unicode 17).

mod support;

use bmux_text::bidi::{
    BracketInfo, Direction, REMOVED, line_levels, reorder_visual, resolve_paragraph,
};
use bmux_text::props::{BidiClass, bidi_class};

fn class_by_name(name: &str) -> BidiClass {
    support::bidi_class_by_name(name)
}

/// Visual order of the characters that were not removed by X9.
fn visual(classes: &[BidiClass], levels: &[u8], para_level: u8) -> Vec<usize> {
    let line = line_levels(classes, levels, para_level);
    let kept: Vec<usize> = (0..levels.len())
        .filter(|&i| levels[i] != REMOVED)
        .collect();
    let kept_levels: Vec<u8> = kept.iter().map(|&i| line[i]).collect();
    reorder_visual(&kept_levels)
        .into_iter()
        .map(|k| kept[k])
        .collect()
}

/// Levels after rule L1 (as the test files record them), with removed characters as `x`.
fn format_levels(classes: &[BidiClass], levels: &[u8], para_level: u8) -> String {
    let line = line_levels(classes, levels, para_level);
    levels
        .iter()
        .zip(line)
        .map(|(&l, line)| {
            if l == REMOVED {
                "x".to_owned()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn bidi_test_txt() {
    let text = support::gunzip("BidiTest.txt.gz");
    let mut expected_levels = String::new();
    let mut expected_order = String::new();
    let (mut cases, mut failures) = (0usize, Vec::new());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("@Levels:") {
            expected_levels = rest.split_whitespace().collect::<Vec<_>>().join(" ");
            continue;
        }
        if let Some(rest) = line.strip_prefix("@Reorder:") {
            expected_order = rest.split_whitespace().collect::<Vec<_>>().join(" ");
            continue;
        }
        if line.starts_with('@') {
            continue;
        }
        let (input, bits) = line.split_once(';').unwrap();
        let classes: Vec<BidiClass> = input.split_whitespace().map(class_by_name).collect();
        let bits = u8::from_str_radix(bits.trim(), 16).unwrap();
        for (bit, direction) in [
            (1, None),
            (2, Some(Direction::Ltr)),
            (4, Some(Direction::Rtl)),
        ] {
            if bits & bit == 0 {
                continue;
            }
            cases += 1;
            let resolved = resolve_paragraph(&classes, |_| None, direction);
            let levels = format_levels(&classes, &resolved.levels, resolved.level);
            let order = visual(&classes, &resolved.levels, resolved.level)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            if levels != expected_levels || order != expected_order {
                failures.push(format!(
                    "{input} ({direction:?}): levels {levels} want {expected_levels}; order {order} want {expected_order}"
                ));
            }
        }
    }
    assert!(cases > 400_000, "only {cases} cases parsed");
    assert!(
        failures.is_empty(),
        "{} of {cases} BidiTest cases failed:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn bidi_character_test_txt() {
    let text = support::gunzip("BidiCharacterTest.txt.gz");
    let (mut cases, mut failures) = (0usize, Vec::new());
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(';').collect();
        let chars: Vec<char> = fields[0]
            .split_whitespace()
            .map(|h| char::from_u32(u32::from_str_radix(h, 16).unwrap()).unwrap())
            .collect();
        let direction = match fields[1] {
            "0" => Some(Direction::Ltr),
            "1" => Some(Direction::Rtl),
            _ => None,
        };
        let classes: Vec<BidiClass> = chars.iter().map(|&c| bidi_class(c)).collect();
        cases += 1;
        let resolved = resolve_paragraph(&classes, |i| BracketInfo::of(chars[i]), direction);
        let levels = format_levels(&classes, &resolved.levels, resolved.level);
        let order = visual(&classes, &resolved.levels, resolved.level)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let want_levels = fields[3].split_whitespace().collect::<Vec<_>>().join(" ");
        let want_order = fields[4].split_whitespace().collect::<Vec<_>>().join(" ");
        if resolved.level.to_string() != fields[2] || levels != want_levels || order != want_order {
            failures.push(format!(
                "{}: para {} want {}; levels {levels} want {want_levels}; order {order} want {want_order}",
                fields[0], resolved.level, fields[2]
            ));
        }
    }
    assert!(cases > 90_000, "only {cases} cases parsed");
    assert!(
        failures.is_empty(),
        "{} of {cases} BidiCharacterTest cases failed:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn deep_nesting_overflows_gracefully() {
    let mut classes = vec![BidiClass::RLE; 200];
    classes.extend([BidiClass::L, BidiClass::RLI, BidiClass::R, BidiClass::PDI]);
    classes.extend(vec![BidiClass::PDF; 210]);
    classes.push(BidiClass::R);
    let resolved = resolve_paragraph(&classes, |_| None, None);
    let max = resolved
        .levels
        .iter()
        .copied()
        .filter(|&l| l != REMOVED)
        .max()
        .unwrap();
    assert!(max <= bmux_text::bidi::MAX_DEPTH + 1, "{max}");
    assert_eq!(*resolved.levels.last().unwrap(), 1);
}
