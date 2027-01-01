//! The options of Node that a thread has of its own: those of its `execArgv`, and of
//! `NODE_OPTIONS` among its variables.

/// The words of `NODE_OPTIONS`: spaces separate them, unless they are between quotation marks,
/// where a backslash takes the next character as it is.
///
/// # Errors
///
/// * A quotation mark or a backslash has nothing after it. The text is for people.
pub fn option_words(text: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut is_quoted = false;
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        match c {
            ' ' if !is_quoted => words.extend(word.take()),
            '"' => {
                is_quoted = !is_quoted;
                word.get_or_insert_default();
            }
            '\\' if is_quoted => {
                let next = rest.next();
                let next = next.ok_or("invalid value for NODE_OPTIONS (invalid escape)")?;
                word.get_or_insert_default().push(next);
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    if is_quoted {
        return Err("invalid value for NODE_OPTIONS (unterminated string)");
    }
    words.extend(word);
    Ok(words)
}

/// The values of `--conditions` and `-C` among `options`. (No other option takes a value that
/// starts with a `-`.)
pub fn conditions_in(options: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    let mut words = options.iter();
    while let Some(word) = words.next() {
        if matches!(word.as_str(), "-C" | "--conditions") {
            found.extend(words.next().cloned());
        } else if let Some(value) = word.strip_prefix("--conditions=") {
            found.push(value.to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{conditions_in, option_words};

    #[test]
    fn conditions_are_found_among_other_options() {
        let all = option_words(r#"--title x -C a "--conditions=b \"c" --conditions d -C"#).unwrap();
        assert_eq!(conditions_in(&all), ["a", "b \"c", "d"]);
        assert!(option_words("-C \"a").is_err());
        assert!(option_words("\"\\").is_err());
    }
}
