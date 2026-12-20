//! Arabic-style cursive joining: joining types and form assignment.
//!
//! Covers Arabic, Syriac, N'Ko, Mongolian, Mandaic, Manichaean, Psalter Pahlavi, Hanifi
//! Rohingya, Sogdian and other joining scripts.
//!
//! Syriac `fin2` / `fin3` / `med2` (Alaph after Dalath / Rish) are not distinguished; Alaph
//! takes the ordinary final and isolated forms.

use super::joining_table::JOINING;

/// Unicode `Joining_Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoiningType {
    /// Non-joining.
    U,
    /// Join-causing (ZWJ, tatweel).
    C,
    /// Dual-joining.
    D,
    /// Left-joining.
    L,
    /// Right-joining.
    R,
    /// Transparent (marks and most format characters).
    T,
}

/// The joining type of `cp`.
#[must_use]
pub fn joining_type(cp: u32) -> JoiningType {
    JOINING
        .binary_search_by(|&(a, b, _)| {
            if cp < a {
                std::cmp::Ordering::Greater
            } else if cp > b {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .map_or(JoiningType::U, |i| JOINING[i].2)
}

/// The positional form chosen for a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// No form feature applies.
    None,
    /// Isolated (`isol`).
    Isolated,
    /// Final (`fina`).
    Final,
    /// Medial (`medi`).
    Medial,
    /// Initial (`init`).
    Initial,
}

const fn joins_forward(t: JoiningType) -> bool {
    matches!(t, JoiningType::D | JoiningType::L | JoiningType::C)
}

const fn joins_backward(t: JoiningType) -> bool {
    matches!(t, JoiningType::D | JoiningType::R | JoiningType::C)
}

/// Assign forms to code points in logical order.
#[must_use]
pub fn forms(codepoints: &[u32]) -> Vec<Form> {
    let types: Vec<JoiningType> = codepoints.iter().map(|&c| joining_type(c)).collect();
    let mut out = vec![Form::None; codepoints.len()];
    let mut prev: Option<usize> = None;
    let mut joined_prev = vec![false; codepoints.len()];
    let mut joined_next = vec![false; codepoints.len()];
    for (i, &t) in types.iter().enumerate() {
        if t == JoiningType::T {
            continue;
        }
        if let Some(p) = prev
            && joins_forward(types[p])
            && joins_backward(t)
        {
            joined_next[p] = true;
            joined_prev[i] = true;
        }
        prev = Some(i);
    }
    for (i, &t) in types.iter().enumerate() {
        out[i] = match t {
            JoiningType::D | JoiningType::C => match (joined_prev[i], joined_next[i]) {
                (true, true) => Form::Medial,
                (true, false) => Form::Final,
                (false, true) => Form::Initial,
                (false, false) => Form::Isolated,
            },
            JoiningType::R => {
                if joined_prev[i] {
                    Form::Final
                } else {
                    Form::Isolated
                }
            }
            JoiningType::L => {
                if joined_next[i] {
                    Form::Initial
                } else {
                    Form::Isolated
                }
            }
            _ => Form::None,
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_types_come_from_unicode_data() {
        assert_eq!(joining_type(0x0628), JoiningType::D); // beh
        assert_eq!(joining_type(0x0627), JoiningType::R); // alef
        assert_eq!(joining_type(0x064E), JoiningType::T); // fatha
        assert_eq!(joining_type(0x0640), JoiningType::C); // tatweel
        assert_eq!(joining_type(0x200D), JoiningType::C); // ZWJ
        assert_eq!(joining_type(0x0041), JoiningType::U);
        assert_eq!(joining_type(0x0301), JoiningType::T);
    }

    #[test]
    fn forms_follow_joining_rules() {
        // beh beh beh: init medi fina.
        assert_eq!(
            forms(&[0x0628, 0x0628, 0x0628]),
            vec![Form::Initial, Form::Medial, Form::Final]
        );
        // alef beh: alef does not join forward, so beh is isolated.
        assert_eq!(
            forms(&[0x0627, 0x0628]),
            vec![Form::Isolated, Form::Isolated]
        );
        // beh + fatha + alef: transparent mark is skipped.
        assert_eq!(
            forms(&[0x0628, 0x064E, 0x0627]),
            vec![Form::Initial, Form::None, Form::Final]
        );
        // ZWNJ breaks joining.
        assert_eq!(
            forms(&[0x0628, 0x200C, 0x0628]),
            vec![Form::Isolated, Form::None, Form::Isolated]
        );
    }
}
