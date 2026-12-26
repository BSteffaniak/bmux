//! Settings for elements in the comments a file starts with: `/** @jsx h */`.

use crate::lexer::is_line_end;

#[derive(Debug, Default)]
pub struct Comments<'a> {
    /// `@jsx h`: what is called for elements.
    pub factory: Option<&'a str>,
    /// `@jsxFrag h.Fragment`: what a fragment is.
    pub fragment: Option<&'a str>,
    /// `@jsxImportSource preact`
    pub import_source: Option<&'a str>,
    /// `@jsxRuntime automatic` or `classic`
    pub runtime: Option<&'a str>,
}

impl<'a> Comments<'a> {
    /// Reads the comments before the first token, after `start`. Only those in `/* */` count.
    pub fn read(source: &'a str, start: usize) -> Self {
        let mut result = Self::default();
        let mut rest = &source[start..];
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if rest.starts_with("//") {
                rest = &rest[rest.find(is_line_end).unwrap_or(rest.len())..];
            } else if rest.starts_with("/*")
                && let Some(end) = rest[2..].find("*/")
            {
                let (comment, after) = rest.split_at(end + 4);
                result.comment(comment);
                rest = after;
            } else {
                return result;
            }
        }
    }

    /// Notes the first setting of each line, which has its value up to the next blank.
    fn comment(&mut self, comment: &'a str) {
        let mut rest = comment;
        while let Some(at) = rest.find('@') {
            rest = &rest[at + 1..];
            let (name, after) = rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()));
            // The value may be on another line.
            let after = after.trim_start();
            let (line, after) = after.split_at(after.find(is_line_end).unwrap_or(after.len()));
            if name.is_empty() {
                continue;
            }
            rest = after;
            let Some(value) = line.split_whitespace().next() else {
                continue;
            };
            match name.to_ascii_lowercase().as_str() {
                "jsx" => self.factory = self.factory.or(Some(value)),
                "jsxfrag" => self.fragment = self.fragment.or(Some(value)),
                "jsximportsource" => self.import_source = Some(value),
                "jsxruntime" => self.runtime = Some(value),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_in_the_first_comments() {
        let read = |source| {
            let found = Comments::read(source, 0);
            [
                found.factory,
                found.fragment,
                found.import_source,
                found.runtime,
            ]
            .map(Option::unwrap_or_default)
            .join(" ")
        };
        for (source, expected) in [
            ("/** @jsx h */", "h   "),
            ("/** @jsx h\n * @JsxFrag F\n */", "h F  "),
            ("/* @jsx h @jsxFrag F */", "h   "),
            ("/* a @param @jsx h */", "   "),
            ("// @jsx h\n/* @jsxRuntime classic */", "   classic"),
            ("/* @jsx a */ /* @jsx b */", "a   "),
            ("/*@jsxImportSource a*//*@jsxImportSource b */", "  b "),
            ("/* @jsx */", "*/   "),
            ("/* @ @jsx h */", "h   "),
            ("/* @jsx", "   "),
            ("a /* @jsx h */", "   "),
        ] {
            assert_eq!(read(source), expected, "{source}");
        }
    }
}
