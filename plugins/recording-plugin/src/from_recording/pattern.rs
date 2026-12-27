//! Regexes for lines of a screen that also match the next run's.
//!
//! Numbers, dates, and names made at random differ from run to run. The first
//! are common and leave enough of a line to know it by; a line with one of the
//! others is [`LinePattern::variable`], and better left unchecked.

/// A regex for a line, for a quoted value of the DSL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinePattern {
    pub(super) regex: String,
    /// It holds a date, or a name that looks made at random.
    pub(super) variable: bool,
}

const ANY_WORD: &str = "\\w+";
const NUMBER: &str = "\\d+";
const HALF_OF_DAY: &str = "[AaPp][Mm]";
/// What stands before the random part of a temporary file's name.
const TEMPORARY: &str = "tmp.";
/// Names of errors begin as they like: `OSError`, `JSONDecodeError`.
const ERRORS: [&str; 2] = ["Error", "Exception"];
const UUID: &str = "[0-9a-fA-F]+(?:-[0-9a-fA-F]+)+";

/// A number this long may as well be a hash that happens to have no letter.
const HASH_LENGTH: usize = 7;

const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Whether `word` is one of `names`, whole or as its first three letters.
fn names(names: &[&str], word: &str) -> bool {
    names.iter().any(|name| *name == word || name[..3] == *word)
}

fn half_of_day(word: &str) -> bool {
    ["am", "pm"]
        .iter()
        .any(|half| word.eq_ignore_ascii_case(half))
}

/// All of `text`, literally.
fn push_literal(regex: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            // The DSL reads a backslash before a quote as that quote.
            '\\' => regex.push_str("\\x5c"),
            '\'' => regex.push_str("\\x27"),
            '"' => regex.push_str("\\x22"),
            '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                regex.push('\\');
                regex.push(ch);
            }
            _ => regex.push(ch),
        }
    }
}

/// The length of the UUID that `text` begins with.
fn uuid_length(text: &str) -> Option<usize> {
    const LENGTH: usize = 36;
    let bytes = text.as_bytes();
    let is_uuid = bytes.len() >= LENGTH
        && bytes[..LENGTH].iter().enumerate().all(|(at, byte)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && !bytes.get(LENGTH).is_some_and(u8::is_ascii_alphanumeric);
    is_uuid.then_some(LENGTH)
}

/// Whether letters are cased as words are: `word`, `WORD` or `Word`.
fn cased_as_a_word(letters: &str) -> bool {
    let lower = |text: &str| text.bytes().all(|byte| byte.is_ascii_lowercase());
    lower(letters) || letters.bytes().all(|byte| byte.is_ascii_uppercase()) || lower(&letters[1..])
}

/// Whether letters are cased as chance has them, rather than as `word`, `WORD`
/// or `JavaScript`: words of three letters or more, put together. Names of errors
/// are not.
fn cased_at_random(letters: &str) -> bool {
    letters.len() >= 6
        && !cased_as_a_word(letters)
        && !ERRORS.iter().any(|error| letters.ends_with(error))
        && letters[1..]
            .split(|ch: char| ch.is_ascii_uppercase())
            .any(|rest| rest.len() < 2)
}

/// Add an ASCII word of letters and digits. Returns whether it is variable.
fn push_word(regex: &mut String, word: &str) -> bool {
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    if digits == word.len() {
        regex.push_str(if digits >= HASH_LENGTH {
            ANY_WORD
        } else {
            NUMBER
        });
        return false;
    }
    if digits == 0 {
        if names(&DAYS, word) || names(&MONTHS, word) || cased_at_random(word) {
            regex.push_str(ANY_WORD);
            return true;
        }
        push_literal(regex, word);
        return false;
    }
    let hash = word.len() >= HASH_LENGTH && word.bytes().all(|byte| byte.is_ascii_hexdigit());
    // `file12` and `12ms` are a word and a number; anything else is a jumble.
    let front = word.trim_end_matches(|ch: char| ch.is_ascii_digit());
    let back = word.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if !hash && front.len() + digits == word.len() && cased_as_a_word(front) {
        push_literal(regex, front);
        regex.push_str(NUMBER);
        return false;
    }
    if !hash && back.len() + digits == word.len() && cased_as_a_word(back) {
        regex.push_str(NUMBER);
        if half_of_day(back) {
            regex.push_str(HALF_OF_DAY);
            return true;
        }
        push_literal(regex, back);
        return false;
    }
    regex.push_str(ANY_WORD);
    true
}

/// Whether what follows `text` is the random part of a temporary file's name.
fn begins_temporary(text: &str) -> bool {
    text.strip_suffix(TEMPORARY)
        .is_some_and(|before| !before.ends_with(char::is_alphanumeric))
}

/// Build a pattern from a screen line.
pub(super) fn line_pattern(line: &str) -> LinePattern {
    let mut regex = String::new();
    let mut variable = false;
    // What the last word was: it says how to read what follows.
    let (mut after_month, mut after_number) = (false, false);
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let length = if let Some(length) = uuid_length(rest) {
            regex.push_str(UUID);
            variable = true;
            (after_month, after_number) = (false, false);
            length
        } else if first.is_alphanumeric() {
            let length = rest
                .find(|ch: char| !ch.is_alphanumeric())
                .unwrap_or(rest.len());
            let word = &rest[..length];
            if !word.is_ascii() {
                push_literal(&mut regex, word);
            } else if after_number && half_of_day(word) {
                regex.push_str(HALF_OF_DAY);
                variable = true;
            } else if begins_temporary(&line[..line.len() - rest.len()]) {
                // What `mktemp` makes up may look like any word.
                regex.push_str(ANY_WORD);
                variable = true;
            } else {
                variable |= push_word(&mut regex, word);
            }
            after_month = names(&MONTHS, word);
            after_number = word.bytes().all(|byte| byte.is_ascii_digit());
            length
        } else if first == ' ' {
            let length = rest.find(|ch| ch != ' ').unwrap_or(rest.len());
            let number_next = rest[length..].starts_with(|ch: char| ch.is_ascii_digit());
            // Numbers are padded to line up: `Dec  6`, `Dec 26`.
            if number_next && (length > 1 || after_month) {
                regex.push_str(" +");
            } else {
                regex.push_str(&rest[..length]);
            }
            length
        } else {
            push_literal(&mut regex, &rest[..first.len_utf8()]);
            (after_month, after_number) = (false, false);
            first.len_utf8()
        };
        rest = &rest[length..];
    }
    LinePattern { regex, variable }
}
