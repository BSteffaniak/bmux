//! Module script resolution and loading: URL specifiers against the
//! importing module, bare specifiers through the page's import maps, and
//! sources fetched under the page policy.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::host::WebHost;
use crate::runtime::ModuleLoader;

/// One specifier map of an import map: specifier keys to URLs, longest keys
/// first for prefix (`"lib/"`) matches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SpecifierMap(BTreeMap<String, String>);

impl SpecifierMap {
    fn resolve(&self, specifier: &str) -> Option<String> {
        if let Some(url) = self.0.get(specifier) {
            return Some(url.clone());
        }
        self.0
            .iter()
            .filter(|(key, _)| key.ends_with('/') && specifier.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .and_then(|(key, url)| {
                let rest = &specifier[key.len()..];
                switchy_url::Url::parse(url)
                    .ok()?
                    .join(rest)
                    .ok()
                    .map(|joined| joined.href().to_string())
            })
    }
}

/// The page's module resolver and loader.
pub struct PageModules {
    host: Rc<dyn WebHost>,
    imports: RefCell<SpecifierMap>,
    scopes: RefCell<BTreeMap<String, SpecifierMap>>,
    /// The modules each module that went ahead imports, by URL (until the import maps change).
    graph: RefCell<BTreeMap<String, Rc<[String]>>>,
}

impl PageModules {
    /// Modules of the document `host` holds.
    #[must_use]
    pub fn new(host: Rc<dyn WebHost>) -> Self {
        Self {
            host,
            imports: RefCell::new(SpecifierMap::default()),
            scopes: RefCell::new(BTreeMap::new()),
            graph: RefCell::default(),
        }
    }

    /// Merge an import map (the text of `<script type="importmap">`), with
    /// relative addresses resolved against `base`.
    ///
    /// # Errors
    ///
    /// * The text is not an import map.
    pub fn add_import_map(&self, text: &str, base: &str) -> Result<(), String> {
        let map = parse_import_map(text, base)?;
        self.graph.borrow_mut().clear();
        for (key, url) in map.imports.0 {
            self.imports.borrow_mut().0.entry(key).or_insert(url);
        }
        let mut scopes = self.scopes.borrow_mut();
        for (scope, entries) in map.scopes {
            let target = scopes.entry(scope).or_default();
            for (key, url) in entries.0 {
                target.0.entry(key).or_insert(url);
            }
        }
        Ok(())
    }

    /// Whether the module at `url` and all it imports statically can be had without waiting
    /// for the network. Those that cannot start to load beside the page.
    #[must_use]
    pub fn is_ready(&self, url: &str) -> bool {
        self.are_ready(vec![url.to_string()])
    }

    /// [`Self::is_ready`] for what a module imports whose text is at hand: `specifiers`,
    /// resolved against `base`.
    #[must_use]
    pub fn imports_are_ready(&self, base: &str, specifiers: &[String]) -> bool {
        self.are_ready(self.resolve_all(base, specifiers))
    }

    fn resolve_all(&self, base: &str, specifiers: &[String]) -> Vec<String> {
        // (What does not resolve fails when it is imported.)
        specifiers
            .iter()
            .filter_map(|specifier| self.resolve(base, specifier).ok())
            .collect()
    }

    fn are_ready(&self, mut open: Vec<String>) -> bool {
        let mut seen = BTreeSet::new();
        let mut all = true;
        while let Some(url) = open.pop() {
            if seen.contains(&url) {
                continue;
            }
            let known = self.graph.borrow().get(&url).cloned();
            if let Some(imports) = known {
                open.extend(imports.iter().cloned());
            } else if !self.host.load_script_ahead(None, &url, true) {
                all = false;
            } else if let Some(specifiers) = self.host.imports_ahead(None, &url) {
                let imports: Rc<[String]> = self.resolve_all(&url, &specifiers).into();
                open.extend(imports.iter().cloned());
                self.graph.borrow_mut().insert(url.clone(), imports);
            }
            seen.insert(url);
        }
        all
    }

    fn mapped(&self, base: &str, specifier: &str) -> Option<String> {
        let scopes = self.scopes.borrow();
        let mut matching: Vec<(&String, &SpecifierMap)> = scopes
            .iter()
            .filter(|(scope, _)| {
                base == scope.as_str() || (scope.ends_with('/') && base.starts_with(scope.as_str()))
            })
            .collect();
        matching.sort_by_key(|(scope, _)| std::cmp::Reverse(scope.len()));
        matching
            .into_iter()
            .find_map(|(_, map)| map.resolve(specifier))
            .or_else(|| self.imports.borrow().resolve(specifier))
    }
}

fn is_url_like(specifier: &str) -> bool {
    specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../")
}

impl ModuleLoader for PageModules {
    fn resolve(&self, base: &str, specifier: &str) -> Result<String, String> {
        // A URL-like specifier is resolved first, then looked up in the map
        // (import maps may remap URLs too).
        let as_url = if is_url_like(specifier) {
            switchy_url::Url::parse(base)
                .ok()
                .and_then(|base| base.join(specifier).ok())
                .map(|url| url.href().to_string())
        } else {
            switchy_url::Url::parse(specifier)
                .ok()
                .map(|url| url.href().to_string())
        };
        let key = as_url.as_deref().unwrap_or(specifier);
        if let Some(mapped) = self.mapped(base, key) {
            return Ok(mapped);
        }
        as_url.ok_or_else(|| {
            format!(
                "Failed to resolve module specifier \"{specifier}\": relative references must \
                 start with \"/\", \"./\" or \"../\""
            )
        })
    }

    fn load(&self, url: &str) -> Result<String, String> {
        self.host
            .fetch(url)
            // Valid UTF-8 (nearly every module) becomes the text without a copy.
            .map(|bytes| {
                String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
            })
            .map_err(|message| format!("cannot load module {url}: {message}"))
    }
}

/// A parsed import map.
#[derive(Debug, Default)]
struct ImportMap {
    imports: SpecifierMap,
    scopes: BTreeMap<String, SpecifierMap>,
}

fn parse_import_map(text: &str, base: &str) -> Result<ImportMap, String> {
    let value = json::parse(text).map_err(|error| format!("invalid import map: {error}"))?;
    let json::Value::Object(top) = value else {
        return Err("invalid import map: the top level must be an object".to_string());
    };
    let base_url = switchy_url::Url::parse(base).ok();
    let resolve_address = |address: &str| -> Option<String> {
        if is_url_like(address) {
            base_url
                .as_ref()?
                .join(address)
                .ok()
                .map(|url| url.href().to_string())
        } else {
            switchy_url::Url::parse(address)
                .ok()
                .map(|url| url.href().to_string())
        }
    };
    let specifier_map = |value: &json::Value| -> SpecifierMap {
        let mut map = SpecifierMap::default();
        if let json::Value::Object(entries) = value {
            for (key, address) in entries {
                let json::Value::String(address) = address else {
                    continue;
                };
                let Some(url) = resolve_address(address) else {
                    continue;
                };
                if key.ends_with('/') && !url.ends_with('/') {
                    continue;
                }
                let key = if is_url_like(key) {
                    resolve_address(key).unwrap_or_else(|| key.clone())
                } else {
                    key.clone()
                };
                map.0.insert(key, url);
            }
        }
        map
    };
    let mut map = ImportMap::default();
    for (key, value) in &top {
        match key.as_str() {
            "imports" => map.imports = specifier_map(value),
            "scopes" => {
                if let json::Value::Object(scopes) = value {
                    for (scope, entries) in scopes {
                        let scope = resolve_address(scope).unwrap_or_else(|| scope.clone());
                        map.scopes.insert(scope, specifier_map(entries));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(map)
}

/// A minimal JSON reader for import maps (objects of strings).
mod json {
    use std::collections::BTreeMap;

    /// A JSON value.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Number(f64),
        String(String),
        Array(Vec<Self>),
        Object(Vec<(String, Self)>),
    }

    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    /// Parse a JSON text.
    pub fn parse(text: &str) -> Result<Value, String> {
        let mut reader = Reader {
            bytes: text.as_bytes(),
            at: 0,
        };
        let value = reader.value(0)?;
        reader.space();
        if reader.at != reader.bytes.len() {
            return Err(format!("unexpected text at byte {}", reader.at));
        }
        Ok(value)
    }

    impl Reader<'_> {
        fn space(&mut self) {
            while self
                .bytes
                .get(self.at)
                .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            {
                self.at += 1;
            }
        }

        fn eat(&mut self, byte: u8) -> Result<(), String> {
            self.space();
            if self.bytes.get(self.at) == Some(&byte) {
                self.at += 1;
                Ok(())
            } else {
                Err(format!("expected '{}' at byte {}", byte as char, self.at))
            }
        }

        fn value(&mut self, depth: usize) -> Result<Value, String> {
            if depth > 64 {
                return Err("nesting too deep".to_string());
            }
            self.space();
            match self.bytes.get(self.at) {
                Some(b'{') => {
                    self.at += 1;
                    let mut entries = Vec::new();
                    let mut seen = BTreeMap::new();
                    self.space();
                    if self.bytes.get(self.at) == Some(&b'}') {
                        self.at += 1;
                        return Ok(Value::Object(entries));
                    }
                    loop {
                        self.space();
                        let key = self.string()?;
                        self.eat(b':')?;
                        let value = self.value(depth + 1)?;
                        if let Some(&index) = seen.get(&key) {
                            entries[index] = (key, value);
                        } else {
                            seen.insert(key.clone(), entries.len());
                            entries.push((key, value));
                        }
                        self.space();
                        match self.bytes.get(self.at) {
                            Some(b',') => self.at += 1,
                            Some(b'}') => {
                                self.at += 1;
                                return Ok(Value::Object(entries));
                            }
                            _ => return Err(format!("expected ',' or '}}' at byte {}", self.at)),
                        }
                    }
                }
                Some(b'[') => {
                    self.at += 1;
                    let mut items = Vec::new();
                    self.space();
                    if self.bytes.get(self.at) == Some(&b']') {
                        self.at += 1;
                        return Ok(Value::Array(items));
                    }
                    loop {
                        items.push(self.value(depth + 1)?);
                        self.space();
                        match self.bytes.get(self.at) {
                            Some(b',') => self.at += 1,
                            Some(b']') => {
                                self.at += 1;
                                return Ok(Value::Array(items));
                            }
                            _ => return Err(format!("expected ',' or ']' at byte {}", self.at)),
                        }
                    }
                }
                Some(b'"') => self.string().map(Value::String),
                Some(b't') => self.word("true", Value::Bool(true)),
                Some(b'f') => self.word("false", Value::Bool(false)),
                Some(b'n') => self.word("null", Value::Null),
                Some(_) => self.number(),
                None => Err("unexpected end of text".to_string()),
            }
        }

        fn word(&mut self, word: &str, value: Value) -> Result<Value, String> {
            if self.bytes[self.at..].starts_with(word.as_bytes()) {
                self.at += word.len();
                Ok(value)
            } else {
                Err(format!("unexpected text at byte {}", self.at))
            }
        }

        fn number(&mut self) -> Result<Value, String> {
            let start = self.at;
            while self.bytes.get(self.at).is_some_and(|b| {
                b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E')
            }) {
                self.at += 1;
            }
            std::str::from_utf8(&self.bytes[start..self.at])
                .ok()
                .and_then(|text| text.parse().ok())
                .map(Value::Number)
                .ok_or_else(|| format!("invalid number at byte {start}"))
        }

        fn hex4(&mut self) -> Result<u32, String> {
            let digits = self
                .bytes
                .get(self.at..self.at + 4)
                .and_then(|d| std::str::from_utf8(d).ok())
                .and_then(|d| u32::from_str_radix(d, 16).ok())
                .ok_or_else(|| format!("invalid escape at byte {}", self.at))?;
            self.at += 4;
            Ok(digits)
        }

        fn string(&mut self) -> Result<String, String> {
            if self.bytes.get(self.at) != Some(&b'"') {
                return Err(format!("expected a string at byte {}", self.at));
            }
            self.at += 1;
            let mut out = String::new();
            loop {
                let start = self.at;
                while self
                    .bytes
                    .get(self.at)
                    .is_some_and(|b| *b != b'"' && *b != b'\\')
                {
                    self.at += 1;
                }
                out.push_str(
                    std::str::from_utf8(&self.bytes[start..self.at])
                        .map_err(|_| "invalid UTF-8".to_string())?,
                );
                match self.bytes.get(self.at) {
                    Some(b'"') => {
                        self.at += 1;
                        return Ok(out);
                    }
                    Some(b'\\') => {
                        self.at += 1;
                        let escape = *self.bytes.get(self.at).ok_or("unterminated string")?;
                        self.at += 1;
                        match escape {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{8}'),
                            b'f' => out.push('\u{c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let mut code = self.hex4()?;
                                if (0xd800..0xdc00).contains(&code)
                                    && self.bytes.get(self.at..self.at + 2) == Some(b"\\u")
                                {
                                    self.at += 2;
                                    let low = self.hex4()?;
                                    code = 0x10000
                                        + ((code - 0xd800) << 10)
                                        + (low.wrapping_sub(0xdc00) & 0x3ff);
                                }
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                            _ => return Err(format!("invalid escape at byte {}", self.at - 1)),
                        }
                    }
                    _ => return Err("unterminated string".to_string()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_maps_resolve_exact_prefix_and_scoped_specifiers() {
        let map = parse_import_map(
            r#"{"imports": {"preact": "./vendor/preact.mjs", "lib/": "https://cdn.test/lib/",
                "bad/": "./no-slash"},
               "scopes": {"/admin/": {"preact": "/admin/preact.mjs"}}}"#,
            "https://app.test/index.html",
        )
        .unwrap();
        assert_eq!(
            map.imports.resolve("preact").as_deref(),
            Some("https://app.test/vendor/preact.mjs")
        );
        assert_eq!(
            map.imports.resolve("lib/a/b.js").as_deref(),
            Some("https://cdn.test/lib/a/b.js")
        );
        assert_eq!(map.imports.resolve("bad/x"), None);
        assert_eq!(
            map.scopes["https://app.test/admin/"]
                .resolve("preact")
                .as_deref(),
            Some("https://app.test/admin/preact.mjs")
        );
    }

    #[test]
    fn json_reads_escapes_and_rejects_garbage() {
        assert_eq!(
            json::parse(r#"{"aé😀": [1, true, null, "x\n"]}"#).unwrap(),
            json::Value::Object(vec![(
                "aé😀".to_string(),
                json::Value::Array(vec![
                    json::Value::Number(1.0),
                    json::Value::Bool(true),
                    json::Value::Null,
                    json::Value::String("x\n".to_string()),
                ])
            )])
        );
        assert!(json::parse("{").is_err());
        assert!(json::parse("{} x").is_err());
    }
}
