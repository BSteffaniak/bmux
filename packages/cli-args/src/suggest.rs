//! "Did you mean" suggestions by Jaro similarity.

/// Similarity above which a name is suggested.
const THRESHOLD: f64 = 0.7;

/// Candidates similar to `given`, least similar first (so the last is the
/// best match); equally similar candidates keep their order.
pub fn similar<'a>(given: &str, candidates: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut ranked: Vec<(f64, String)> = Vec::new();
    for candidate in candidates {
        let confidence = jaro(given, candidate);
        if confidence > THRESHOLD {
            let position = ranked
                .iter()
                .position(|(existing, _)| *existing > confidence)
                .unwrap_or(ranked.len());
            ranked.insert(position, (confidence, candidate.to_owned()));
        }
    }
    ranked.into_iter().map(|(_, name)| name).collect()
}

/// Jaro similarity of two strings, by characters: 1.0 for equal strings,
/// 0.0 when nothing matches.
pub fn jaro(left: &str, right: &str) -> f64 {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let window = (left.len().max(right.len()) / 2).saturating_sub(1);
    let mut right_used = vec![false; right.len()];
    let mut left_matches = Vec::new();
    for (index, ch) in left.iter().enumerate() {
        let start = index.saturating_sub(window);
        let end = (index + window + 1).min(right.len());
        if start >= end {
            continue;
        }
        if let Some(found) =
            (start..end).find(|&candidate| !right_used[candidate] && right[candidate] == *ch)
        {
            right_used[found] = true;
            left_matches.push(*ch);
        }
    }
    if left_matches.is_empty() {
        return 0.0;
    }
    let right_matches = right
        .iter()
        .zip(&right_used)
        .filter_map(|(ch, used)| used.then_some(*ch));
    let transpositions = left_matches
        .iter()
        .zip(right_matches)
        .filter(|(left, right)| *left != right)
        .count()
        / 2;
    #[allow(clippy::cast_precision_loss)] // String lengths are far below 2^52.
    let (matches, left_len, right_len, transpositions) = (
        left_matches.len() as f64,
        left.len() as f64,
        right.len() as f64,
        transpositions as f64,
    );
    (matches / left_len + matches / right_len + (matches - transpositions) / matches) / 3.0
}

#[cfg(test)]
mod tests {
    use super::{jaro, similar};

    fn close(left: f64, right: f64) -> bool {
        (left - right).abs() < 1e-3
    }

    #[test]
    fn published_jaro_values() {
        assert!(close(jaro("MARTHA", "MARHTA"), 0.944));
        assert!(close(jaro("DIXON", "DICKSONX"), 0.767));
        assert!(close(jaro("JELLYFISH", "SMELLYFISH"), 0.896));
        assert!(close(jaro("", ""), 1.0));
        assert!(close(jaro("a", ""), 0.0));
        assert!(close(jaro("abc", "xyz"), 0.0));
    }

    #[test]
    fn suggests_best_last() {
        assert_eq!(similar("tst", ["test", "possible", "values"]), ["test"]);
        assert_eq!(similar("te", ["test", "temp"]), ["test", "temp"]);
    }
}
