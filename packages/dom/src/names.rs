//! Name validation (DOM §1.6 *namespaces*, the HTML *valid custom element name*, XML names).

/// A *valid namespace prefix*: non-empty, no ASCII whitespace, U+0000, `/` or `>`.
#[must_use]
pub fn is_valid_namespace_prefix(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| is_ascii_whitespace(c) || matches!(c, '\0' | '/' | '>'))
}

/// A *valid attribute local name*: non-empty, no ASCII whitespace, U+0000, `/`, `=` or `>`.
#[must_use]
pub fn is_valid_attribute_local_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| is_ascii_whitespace(c) || matches!(c, '\0' | '/' | '=' | '>'))
}

/// A *valid element local name*.
#[must_use]
pub fn is_valid_element_local_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        return !name
            .chars()
            .any(|c| is_ascii_whitespace(c) || matches!(c, '\0' | '/' | '>'));
    }
    if !(first == ':' || first == '_' || first as u32 >= 0x80) {
        return false;
    }
    chars.all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '_') || c as u32 >= 0x80
    })
}

/// A *valid doctype name*: no ASCII whitespace, U+0000 or `>`.
#[must_use]
pub fn is_valid_doctype_name(name: &str) -> bool {
    !name
        .chars()
        .any(|c| is_ascii_whitespace(c) || matches!(c, '\0' | '>'))
}

/// ASCII whitespace: TAB, LF, FF, CR, SPACE.
#[must_use]
pub const fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

/// Split on ASCII whitespace (the *ordered set parser* without deduplication).
pub fn split_ascii_whitespace(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_ascii_whitespace).filter(|t| !t.is_empty())
}

/// Strip leading and trailing ASCII whitespace.
#[must_use]
pub fn trim_ascii_whitespace(text: &str) -> &str {
    text.trim_matches(is_ascii_whitespace)
}

const fn is_name_start_char(c: char) -> bool {
    matches!(c,
        ':' | 'A'..='Z' | '_' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

const fn is_name_char(c: char) -> bool {
    is_name_start_char(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

/// Whether `name` matches the XML `Name` production.
#[must_use]
pub fn is_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_name_start_char) && chars.all(is_name_char)
}

const fn is_pcen_char(c: char) -> bool {
    matches!(c,
        '-' | '.' | '0'..='9' | '_' | 'a'..='z' | '\u{B7}'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{37D}'
        | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}' | '\u{203F}'..='\u{2040}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

/// A *valid custom element name* (HTML §4.13.2).
#[must_use]
pub fn is_valid_custom_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) {
        return false;
    }
    if !name.contains('-') || !chars.all(is_pcen_char) {
        return false;
    }
    !matches!(
        name,
        "annotation-xml"
            | "color-profile"
            | "font-face"
            | "font-face-src"
            | "font-face-uri"
            | "font-face-format"
            | "font-face-name"
            | "missing-glyph"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_local_names() {
        assert!(is_valid_element_local_name("div"));
        assert!(is_valid_element_local_name("my-el"));
        assert!(is_valid_element_local_name("a😀"));
        assert!(is_valid_element_local_name("a:b"));
        assert!(is_valid_element_local_name("_x"));
        assert!(is_valid_element_local_name("éa"));
        assert!(!is_valid_element_local_name(""));
        assert!(!is_valid_element_local_name("1a"));
        assert!(!is_valid_element_local_name("-a"));
        assert!(!is_valid_element_local_name("a b"));
        assert!(!is_valid_element_local_name("a>"));
        assert!(!is_valid_element_local_name("_x y"));
    }

    #[test]
    fn attribute_names_and_prefixes() {
        assert!(is_valid_attribute_local_name("data-x"));
        assert!(is_valid_attribute_local_name("1"));
        assert!(!is_valid_attribute_local_name("a=b"));
        assert!(!is_valid_attribute_local_name(""));
        assert!(is_valid_namespace_prefix("svg"));
        assert!(!is_valid_namespace_prefix(""));
        assert!(!is_valid_namespace_prefix("a/b"));
        assert!(is_valid_doctype_name(""));
        assert!(!is_valid_doctype_name("a b"));
    }

    #[test]
    fn custom_element_names() {
        assert!(is_valid_custom_element_name("my-element"));
        assert!(is_valid_custom_element_name("x-😀"));
        assert!(!is_valid_custom_element_name("myelement"));
        assert!(!is_valid_custom_element_name("My-element"));
        assert!(!is_valid_custom_element_name("font-face"));
    }

    #[test]
    fn xml_names() {
        assert!(is_xml_name("xml-stylesheet"));
        assert!(!is_xml_name("1x"));
        assert!(!is_xml_name(""));
    }

    #[test]
    fn whitespace_helpers() {
        assert_eq!(
            split_ascii_whitespace(" a\tb\n c ").collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert_eq!(trim_ascii_whitespace("\n x \t"), "x");
    }
}
