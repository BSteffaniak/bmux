//! Source maps: where the code that a tool wrote comes from, for stacks, `module.findSourceMap`
//! and the coverage.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::SourcePlace;
use bmux_js_resolve::{Json, is_in_node_modules, parse_json, path_to_url, shown, url_to_path};
use switchy_url::Url;

use crate::coverage::url_of;
use crate::host::State;
use crate::modules::{DATA, read_data};
use crate::typescript::Code;

/// What a comment with the address of a map starts with.
const ADDRESS: &str = "sourceMappingURL=";

/// How deeply the sections of a map may have sections.
const MAX_SECTIONS: usize = 8;

/// What `module.getSourceMapsSupport` tells.
#[derive(Debug, Clone, Copy, Default)]
pub struct Support {
    pub is_on: bool,
    /// For files in `node_modules`, too.
    pub node_modules: bool,
    /// Scripts ask for it and hear that they have it. Code of `eval` has no maps.
    pub generated_code: bool,
}

/// The maps of a thread.
#[derive(Default)]
pub struct SourceMaps {
    pub support: Cell<Support>,
    /// By the names of the scripts that name one.
    found: RefCell<BTreeMap<String, Rc<Found>>>,
}

impl SourceMaps {
    /// Wanted for all that is loaded, or not yet.
    pub fn new(is_on: bool) -> Self {
        Self {
            support: Cell::new(Support {
                is_on,
                node_modules: is_on,
                generated_code: is_on,
            }),
            ..Self::default()
        }
    }
}

/// The map of a script.
pub struct Found {
    /// As it was written, but with the addresses of its sources.
    pub json: Json,
    /// How long the lines of the script are, in UTF-16 code units.
    pub lengths: Vec<usize>,
    map: OnceCell<Map>,
}

impl Found {
    pub fn map(&self) -> &Map {
        self.map.get_or_init(|| Map::read(&self.json))
    }
}

impl State {
    /// Keeps the map that the script `name` has, if they are wanted.
    pub fn find_source_map(&self, name: &str, code: &Code) {
        let support = self.source_maps.support.get();
        let counts = self.counting.is_on();
        if !(support.is_on || counts) || code.is_ours() || code.is_typescript() {
            return;
        }
        if !counts && !support.node_modules && is_in_node_modules(Path::new(&shown(name))) {
            return;
        }
        let found = self.source_map_of(name, code.source());
        let mut all = self.source_maps.found.borrow_mut();
        match found {
            Some(found) => all.insert(name.to_string(), Rc::new(found)),
            None => all.remove(name),
        };
    }

    fn source_map_of(&self, name: &str, source: &str) -> Option<Found> {
        let address = address_in(source)?;
        let mut base = Url::parse(&url_of(name)?).ok()?;
        let text = if let Some(rest) = address.strip_prefix(DATA) {
            let (text, is_json) = read_data(address, rest).ok()?;
            is_json.then_some(text)?
        } else {
            base = base.join(address).ok()?;
            self.machine.read(&url_to_path(&base).ok()?).ok()?
        };
        // (Some start with what keeps a page from taking them for a script.)
        let text = text.strip_prefix(")]}'").unwrap_or(&text);
        let mut json = parse_json(text).ok()?;
        place_sources(&mut json, &base, 0);
        if let Json::Object(entries) = &mut json
            && !entries
                .iter()
                .any(|(key, _)| key == "sourceRoot" || key == "sections")
        {
            entries.push(("sourceRoot".to_string(), Json::String(String::new())));
        }
        let lines = source.split(['\n', '\u{2028}', '\u{2029}']);
        Some(Found {
            json,
            lengths: lines.map(|line| line.encode_utf16().count()).collect(),
            map: OnceCell::new(),
        })
    }

    /// The map of the script `name`, which may be a URL.
    pub fn known_source_map(&self, name: &str) -> Option<Rc<Found>> {
        let all = self.source_maps.found.borrow();
        let found = all.get(name).or_else(|| all.get(&shown(name)));
        let found = found.or_else(|| all.get(path_to_url(Path::new(name))?.as_str()));
        found.map(Rc::clone)
    }

    /// The maps of the scripts that have one and are in files, by their URLs.
    pub fn source_maps_by_url(&self) -> Vec<(String, Rc<Found>)> {
        let all = self.source_maps.found.borrow();
        let all = all.iter();
        all.filter_map(|(name, found)| Some((url_of(name)?, Rc::clone(found))))
            .collect()
    }

    /// Where the `line` and `column` of the script `name` come from, for a stack.
    pub fn place_in_source(&self, name: &str, line: u32, column: u32) -> Option<SourcePlace> {
        if !self.source_maps.support.get().is_on {
            return None;
        }
        let found = self.known_source_map(name)?;
        let map = found.map();
        let entry = map.entry(line - 1, column - 1)?;
        let from = entry.from.as_ref()?;
        Some(SourcePlace {
            file: Arc::from(shown(map.sources.get(from.source)?.as_deref()?)),
            line: from.line + 1,
            column: from.column + 1,
            name: from
                .name
                .and_then(|name| map.names.get(name))
                .map(|name| Arc::from(name.as_str())),
        })
    }
}

/// The address in the last comment that has one. What is behind it in its line has to be blank.
fn address_in(source: &str) -> Option<&str> {
    source.rmatch_indices(ADDRESS).find_map(|(at, _)| {
        let before = source[..at].trim_end_matches([' ', '\t']);
        let is_comment = before.len() < at && (before.ends_with("//#") || before.ends_with("//@"));
        let line = source[at + ADDRESS.len()..].lines().next()?.trim_end();
        let is_address = !line.is_empty()
            && !line.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'));
        (is_comment && is_address).then_some(line)
    })
}

/// Gives the sources in `json` their whole addresses.
fn place_sources(json: &mut Json, base: &Url, depth: usize) {
    let Json::Object(entries) = json else {
        return;
    };
    let mut root = String::new();
    for (key, value) in entries.iter_mut() {
        match (key.as_str(), value) {
            ("sourceRoot", Json::String(text)) => root = std::mem::take(text),
            ("sections", Json::Array(sections)) if depth < MAX_SECTIONS => {
                for section in sections {
                    if let Some(map) = section.get_mut("map") {
                        place_sources(map, base, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
    let Some(Json::Array(sources)) = json.get_mut("sources") else {
        return;
    };
    for source in sources {
        if let Json::String(source) = source
            && let Ok(url) = base.join(&format!("{root}{source}"))
        {
            *source = url.into_string();
        }
    }
}

/// Where a part of the code comes from. All numbers count from 0, columns in UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct From {
    pub source: usize,
    pub line: u32,
    pub column: u32,
    pub name: Option<usize>,
}

/// The start of a part of the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub line: u32,
    pub column: u32,
    /// Nowhere, if it is the tool's own.
    pub from: Option<From>,
}

/// What a map says.
#[derive(Debug, Default)]
pub struct Map {
    /// In the order of the code.
    pub entries: Vec<Entry>,
    /// Some are `null`.
    pub sources: Vec<Option<String>>,
    pub names: Vec<String>,
}

impl Map {
    /// What is in there. What is no map has no entries.
    pub fn read(json: &Json) -> Self {
        let mut map = Self::default();
        map.add(json, (0, 0), 0);
        map.entries.sort_by_key(|entry| (entry.line, entry.column));
        map
    }

    /// Adds the map `json` of the code that starts at the line and column `start`.
    fn add(&mut self, json: &Json, start: (u32, u32), depth: usize) {
        if let Some(Json::Array(sections)) = json.get("sections") {
            for section in sections.iter().filter(|_| depth < MAX_SECTIONS) {
                let Some(offset) = section.get("offset") else {
                    continue;
                };
                let (line, column) = (number(offset.get("line")), number(offset.get("column")));
                if let Some(map) = section.get("map") {
                    let column = if line == 0 {
                        start.1.saturating_add(column)
                    } else {
                        column
                    };
                    self.add(map, (start.0.saturating_add(line), column), depth + 1);
                }
            }
            return;
        }
        let (sources, names) = (self.sources.len(), self.names.len());
        let texts = |key: &str| match json.get(key) {
            Some(Json::Array(items)) => items.as_slice(),
            _ => &[],
        };
        let text = |item: &Json| match item {
            Json::String(text) => Some(text.clone()),
            _ => None,
        };
        self.sources.extend(texts("sources").iter().map(text));
        let all = texts("names").iter().map(text);
        self.names.extend(all.map(Option::unwrap_or_default));
        if let Some(Json::String(mappings)) = json.get("mappings") {
            self.add_mappings(mappings, start, sources, names);
        }
    }

    /// Adds the entries of `mappings`, up to where it is at fault, if it is.
    fn add_mappings(&mut self, mappings: &str, start: (u32, u32), sources: usize, names: usize) {
        // The source, its line and its column, and the name.
        let mut last = [0i64; 4];
        for (line, parts) in (0u32..).zip(mappings.split(';')) {
            let mut column = 0;
            for part in parts.split(',').filter(|part| !part.is_empty()) {
                let Some((fields, count)) = fields(part) else {
                    return;
                };
                column += fields[0];
                for (last, field) in last.iter_mut().zip(&fields[1..]) {
                    *last += field;
                }
                let natural = |n: i64| u32::try_from(n).ok();
                let index = |first: usize, n: i64| Some(first + usize::try_from(n).ok()?);
                let from = || {
                    Some(From {
                        source: index(sources, last[0])?,
                        line: natural(last[1])?,
                        column: natural(last[2])?,
                        name: index(names, last[3]).filter(|_| count > 4),
                    })
                };
                let first = if line == 0 { start.1 } else { 0 };
                let Some(column) = natural(column).and_then(|column| column.checked_add(first))
                else {
                    return;
                };
                let from = if count < 4 { None } else { from() };
                let line = start.0.saturating_add(line);
                self.entries.push(Entry { line, column, from });
            }
        }
    }

    /// The entry that the code at `line` and `column` is in.
    fn entry(&self, line: u32, column: u32) -> Option<&Entry> {
        let is_before = |entry: &Entry| (entry.line, entry.column) <= (line, column);
        let count = self.entries.partition_point(is_before);
        self.entries[..count].last()
    }
}

fn number(json: Option<&Json>) -> u32 {
    match json {
        Some(Json::Number(number)) => number.parse().unwrap_or(0),
        _ => 0,
    }
}

/// The numbers of one entry, each in digits of 6 bits, the lowest first, and how many there are.
fn fields(part: &str) -> Option<([i64; 5], usize)> {
    let mut fields = [0; 5];
    let (mut count, mut value, mut shift) = (0, 0i64, 0);
    for byte in part.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        if shift > 30 {
            return None;
        }
        value |= i64::from(digit & 31) << shift;
        shift += 5;
        if digit & 32 == 0 {
            // The lowest bit is the sign.
            let number = value >> 1;
            *fields.get_mut(count)? = if value & 1 == 1 { -number } else { number };
            (count, value, shift) = (count + 1, 0, 0);
        }
    }
    (shift == 0).then_some((fields, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Map {
        Map::read(&parse_json(text).unwrap())
    }

    const fn from(source: usize, line: u32, column: u32, name: Option<usize>) -> From {
        From {
            source,
            line,
            column,
            name,
        }
    }

    #[test]
    fn entries_say_where_code_comes_from() {
        let map = read(
            r#"{"version":3,"sources":["a.ts",null],"names":["f"],"mappings":"EAAA,GCGIA,I;;ADIJ"}"#,
        );
        assert_eq!(map.sources, [Some("a.ts".to_string()), None]);
        let at = |line, column| map.entry(line, column).map(|entry| entry.from.clone());
        assert_eq!(at(0, 1), None);
        assert_eq!(at(0, 2), Some(Some(from(0, 0, 0, None))));
        assert_eq!(at(0, 8), Some(Some(from(1, 3, 4, Some(0)))));
        assert_eq!(at(1, 7), Some(None));
        assert_eq!(at(2, 0), Some(Some(from(0, 7, 0, None))));
        assert_eq!(at(9, 9), Some(Some(from(0, 7, 0, None))));
    }

    #[test]
    fn sections_are_placed() {
        let section = |line, column, source| {
            format!(
                r#"{{"offset":{{"line":{line},"column":{column}}},"map":{{"sources":["{source}"],"names":["n"],"mappings":"AAAAA;CACA"}}}}"#
            )
        };
        let map = read(&format!(
            r#"{{"version":3,"sections":[{},{}]}}"#,
            section(1, 3, "s"),
            section(5, 0, "t")
        ));
        let places: Vec<_> = map.entries.iter().map(|e| (e.line, e.column)).collect();
        assert_eq!(places, [(1, 3), (2, 1), (5, 0), (6, 1)]);
        assert_eq!(map.entries[2].from, Some(from(1, 0, 0, Some(1))));
    }

    #[test]
    fn what_is_no_map_has_what_comes_before_the_fault() {
        for (mappings, count) in [
            ("AAAA,!", 1),
            ("AAAA;g", 1),
            ("D", 0),
            ("AAAAAA", 0),
            ("ggggggggggggB", 0),
            ("", 0),
        ] {
            let map = read(&format!(r#"{{"sources":["a"],"mappings":"{mappings}"}}"#));
            assert_eq!(map.entries.len(), count, "{mappings}");
        }
        assert_eq!(read("[1]").entries, []);
    }

    #[test]
    fn the_last_comment_names_the_map() {
        let found = |text: &'static str| address_in(text);
        assert_eq!(found("a\n//# sourceMappingURL=a.map"), Some("a.map"));
        assert_eq!(found("a //@ sourceMappingURL=b.map \r\nb"), Some("b.map"));
        let two = "//# sourceMappingURL=a\n//# sourceMappingURL=b";
        assert_eq!(found(two), Some("b"));
        for none in [
            "/*# sourceMappingURL=a */",
            "//#sourceMappingURL=a",
            "`//# sourceMappingURL=a`",
            "//# sourceMappingURL=a b",
            "//# sourceMappingURL=",
            "x sourceMappingURL=a",
        ] {
            assert_eq!(found(none), None, "{none}");
        }
    }
}
