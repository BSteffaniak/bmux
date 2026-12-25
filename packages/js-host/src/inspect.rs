//! Values as text for people, in the format of Node's `util.inspect`.
//!
//! The layout rules (when entries share a line, how long arrays are put in columns) are those
//! of Node's `lib/internal/util/inspect.js` (MIT licensed), so output can be compared with it.
//! Everything a script can choose is escaped where it could hold control characters: names,
//! symbols, tags, regular expressions and stack traces, not only strings, so inspected values
//! cannot send escape sequences to a terminal.
//!
//! Inspecting reads internal slots directly and runs script only where the format needs it
//! (`Symbol.toStringTag`, an error's `stack`, `name` and `message`); exceptions there are
//! ignored, but a script being stopped is not.

use std::fmt::Write as _;

use bmux_js::host::{Rooted, SettledState};
use bmux_js::inspect::ObjectView;
use bmux_js::value::{PropertyKey, Throw};
use bmux_js::{Gc, JsResult, JsStr, Runtime, Value};

/// How values are shown.
#[derive(Debug, Clone)]
pub struct InspectOptions {
    /// How many levels of nested objects are shown.
    pub depth: usize,
    /// Most elements of an array, map or set shown.
    pub max_entries: usize,
    /// Most code units of a string inside an object shown.
    pub max_string: usize,
    /// The width objects are broken into lines at.
    pub break_length: usize,
}

impl Default for InspectOptions {
    fn default() -> Self {
        Self {
            depth: 2,
            max_entries: 100,
            max_string: 10_000,
            break_length: 80,
        }
    }
}

/// Levels of innermost objects that may share a line (Node's `compact`).
const COMPACT: usize = 3;
/// Text of one value past which nested objects are no longer shown.
const MAX_TEXT: usize = 1 << 27;
/// Native nesting past which objects are no longer shown, whatever the depth asked for.
const MAX_DEPTH: usize = 200;

/// The text of `value`.
///
/// `show` is the symbol of the prelude's classes that say how to show their objects.
///
/// # Errors
///
/// * The script is being stopped (a limit, an interrupt or an exit).
pub fn inspect(
    rt: &mut Runtime,
    show: Option<&Rooted>,
    value: &Value,
    options: &InspectOptions,
) -> JsResult<String> {
    let table = rt.root_table();
    let mark = table.locals_mark();
    let mut inspector = Inspector {
        rt,
        show,
        options: options.clone(),
        seen: Vec::new(),
        circular: Vec::new(),
        indentation: 0,
        current_depth: 0,
        written: 0,
    };
    let text = inspector.value(value, 0);
    table.release_locals(mark);
    text
}

/// `text` with every control character a terminal could act on written as an escape; line
/// feeds and tabs are kept when `lines`.
#[must_use]
pub fn escape_controls(text: &str, lines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' if lines => out.push(c),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\0'..='\x1f' | '\x7f'..='\u{9f}' => {
                let _ = write!(out, "\\x{:02X}", u32::from(c));
            }
            _ => out.push(c),
        }
    }
    out
}

/// A quoted string literal of `units`: in single quotes, or in the first of double quotes and
/// backticks the text does not hold when it holds single ones.
fn quote(units: &[u16]) -> String {
    let has = |c: char| units.contains(&(c as u16));
    let mark = if !has('\'') {
        '\''
    } else if !has('"') {
        '"'
    } else if !has('`') && !units.windows(2).any(|w| w == [0x24, 0x7b]) {
        '`'
    } else {
        '\''
    };
    let mut out = String::with_capacity(units.len() + 2);
    out.push(mark);
    escape_units(units, mark == '\'', &mut out);
    out.push(mark);
    out
}

fn escape_units(units: &[u16], quotes: bool, out: &mut String) {
    for unit in char::decode_utf16(units.iter().copied()) {
        match unit {
            Ok('\\') => out.push_str("\\\\"),
            Ok('\'') if quotes => out.push_str("\\'"),
            Ok(c @ ('\0'..='\x1f' | '\x7f'..='\u{9f}')) => {
                out.push_str(&escape_controls(c.encode_utf8(&mut [0; 4]), false));
            }
            Ok(c) => out.push(c),
            Err(lone) => {
                let _ = write!(out, "\\u{:x}", lone.unpaired_surrogate());
            }
        }
    }
}

/// Whether `name` is shown without quotes as a property name.
fn is_plain_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Columns a terminal gives `c`.
const fn char_width(c: char) -> usize {
    match c as u32 {
        // Combining marks, zero width characters and variation selectors.
        0..=0x1f
        | 0x7f..=0x9f
        | 0x300..=0x36f
        | 0x200b..=0x200f
        | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f
        | 0xfe20..=0xfe2f
        | 0xe0100..=0xe01ef => 0,
        // East Asian wide and fullwidth characters, and emoji.
        0x1100..=0x115f
        | 0x2329
        | 0x232a
        | 0x2e80..=0x303e
        | 0x3041..=0x3247
        | 0x3250..=0x4dbf
        | 0x4e00..=0xa4c6
        | 0xa960..=0xa97c
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe10..=0xfe19
        | 0xfe30..=0xfe6b
        | 0xff01..=0xff60
        | 0xffe0..=0xffe6
        | 0x1b000..=0x1b001
        | 0x1f200..=0x1f251
        | 0x1f300..=0x1f64f
        | 0x1f680..=0x1f6ff
        | 0x1f900..=0x1f9ff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// Columns a terminal gives `text`.
pub fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// The length of `text` as JavaScript counts it.
fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn more(remaining: usize) -> String {
    let s = if remaining == 1 { "" } else { "s" };
    format!("... {remaining} more item{s}")
}

fn empty_items(count: u64) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("<{count} empty item{s}>")
}

/// What an object's properties belong to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entries {
    Object,
    Array,
}

/// An object's text apart from its entries.
struct Frame {
    base: String,
    open: String,
    close: &'static str,
    entries: Entries,
}

struct Inspector<'a> {
    rt: &'a mut Runtime,
    show: Option<&'a Rooted>,
    options: InspectOptions,
    /// The objects being shown, outermost first.
    seen: Vec<Gc>,
    /// Objects found inside themselves; their reference number is their place here plus one.
    circular: Vec<Gc>,
    indentation: usize,
    /// The depth of the object shown last.
    current_depth: usize,
    written: usize,
}

impl Inspector<'_> {
    /// Keeps `value` alive until the inspection ends (reading properties may run script, and
    /// so collect).
    fn keep(&self, value: &Value) {
        if value.as_cell().is_some() {
            let _ = self.rt.root_table().local(value.clone());
        }
    }

    /// [`Self::keep`] in the middle of a condition: always true.
    fn kept(&self, value: &Value) -> bool {
        self.keep(value);
        true
    }

    /// What `value` is, with the values that says kept alive.
    fn view(&self, value: &Value) -> ObjectView {
        let view = self.rt.object_view(value).unwrap_or(ObjectView::Ordinary);
        // One more than is shown would only be counted.
        let most = self.options.max_entries;
        match &view {
            ObjectView::Map(entries) | ObjectView::CollectionIterator { entries, .. } => {
                for (key, value) in entries.iter().take(most) {
                    self.keep(key);
                    self.keep(value);
                }
            }
            ObjectView::Set(values) => values.iter().take(most).for_each(|v| self.keep(v)),
            ObjectView::Promise(SettledState::Fulfilled(value) | SettledState::Rejected(value))
            | ObjectView::Boxed(value)
            | ObjectView::Proxy(Some((value, _))) => self.keep(value),
            _ => {}
        }
        view
    }

    /// `result`, with an exception as `None`.
    fn attempt<T>(result: JsResult<T>) -> JsResult<Option<T>> {
        match result {
            Ok(v) => Ok(Some(v)),
            Err(Throw::Value(_)) => Ok(None),
            Err(stop) => Err(stop),
        }
    }

    /// `object[name]`, or `None` when reading it throws.
    fn read(&mut self, object: Gc, name: &str) -> JsResult<Option<Value>> {
        let key = self.rt.key(name);
        let value = Self::attempt(self.rt.get(object, key))?;
        if let Some(value) = &value {
            self.keep(value);
        }
        Ok(value)
    }

    fn read_text(&mut self, object: Gc, name: &str) -> JsResult<Option<String>> {
        Ok(match self.read(object, name)? {
            Some(Value::String(s)) => Some(self.rt.string_text(s)),
            _ => None,
        })
    }

    fn string(&self, s: JsStr) -> String {
        let all = self.rt.string_units(s);
        let shown = &all[..all.len().min(self.options.max_string)];
        let mut text =
            if shown.len() > 16 && shown.len() + self.indentation + 4 > self.options.break_length {
                // Long text is shown by lines.
                let lines: Vec<String> = shown
                    .split_inclusive(|&u| u == u16::from(b'\n'))
                    .map(quote)
                    .collect();
                lines.join(&format!(" +\n{}", " ".repeat(self.indentation + 2)))
            } else {
                quote(shown)
            };
        let left = all.len() - shown.len();
        if left > 0 {
            let s = if left == 1 { "" } else { "s" };
            let _ = write!(text, "... {left} more character{s}");
        }
        text
    }

    fn primitive(&mut self, value: &Value) -> String {
        match value {
            Value::String(s) => self.string(*s),
            Value::Number(n) if *n == 0.0 && n.is_sign_negative() => "-0".to_string(),
            Value::BigInt(_) => format!("{}n", self.rt.display_value(value)),
            Value::Symbol(_) => escape_controls(&self.rt.display_value(value), false),
            Value::Null => "null".to_string(),
            Value::Undefined => "undefined".to_string(),
            _ => self.rt.display_value(value),
        }
    }

    fn value(&mut self, value: &Value, depth: usize) -> JsResult<String> {
        let Value::Object(object) = value else {
            return Ok(self.primitive(value));
        };
        self.keep(value);
        let mut object = *object;
        let mut view = self.view(value);
        // A proxy is shown as its target, so no trap runs.
        while let ObjectView::Proxy(inner) = view {
            let Some((target @ Value::Object(g), _)) = inner else {
                return Ok("<Revoked Proxy>".to_string());
            };
            object = g;
            view = self.view(&target);
        }
        if self.seen.contains(&object) {
            let at = self
                .circular
                .iter()
                .position(|o| *o == object)
                .unwrap_or_else(|| {
                    self.circular.push(object);
                    self.circular.len() - 1
                });
            return Ok(format!("[Circular *{}]", at + 1));
        }
        if let Some(text) = self.shown_by_class(object, depth)? {
            return Ok(text);
        }
        self.object(object, &view, depth)
    }

    /// The text of an object whose class (the prelude's) says how to show it.
    fn shown_by_class(&mut self, object: Gc, depth: usize) -> JsResult<Option<String>> {
        let Some(symbol) = self.show.map(Rooted::value) else {
            return Ok(None);
        };
        let this = Value::Object(object);
        let Some(method) = Self::attempt(self.rt.get_by_value(&this, &symbol))? else {
            return Ok(None);
        };
        if !self.rt.is_callable(&method) {
            return Ok(None);
        }
        self.keep(&method);
        // Throws for a prototype object, which is then shown as any other.
        let Some(shown) = Self::attempt(self.rt.call(&method, &this, &[]))? else {
            return Ok(None);
        };
        self.keep(&shown);
        let parts = self.rt.list_from_array_like(&shown)?;
        let [Value::String(name), Value::Object(content)] = parts[..] else {
            return Ok(None);
        };
        let name = self.rt.string_text(name);
        if self.too_deep(depth) {
            return Ok(Some(format!("[{name}]")));
        }
        let frame = Frame {
            base: String::new(),
            open: format!("{name} {{"),
            close: "}",
            entries: Entries::Object,
        };
        let content = Value::Object(content);
        self.keep(&content);
        let output = if self.rt.is_array_object(&content) {
            let mut pairs = Vec::new();
            for pair in self.rt.list_from_array_like(&content)? {
                if let [key, value] = &self.rt.list_from_array_like(&pair)?[..] {
                    pairs.push((key.clone(), value.clone()));
                }
            }
            if pairs.is_empty() {
                return Ok(Some(format!("{name} {{}}")));
            }
            self.current_depth = depth + 1;
            self.map_entries(&pairs, depth + 1)?
        } else {
            let Value::Object(content) = content else {
                return Ok(None);
            };
            self.seen.push(object);
            self.current_depth = depth + 1;
            let keys = self.keys(content, false)?;
            let mut output = Vec::new();
            for key in keys {
                output.push(self.property(content, key, depth + 1, Entries::Object)?);
            }
            self.seen.pop();
            output
        };
        Ok(Some(self.layout(output, &frame, depth + 1, false)))
    }

    const fn too_deep(&self, depth: usize) -> bool {
        depth > self.options.depth || depth > MAX_DEPTH
    }

    /// The name of the constructor of `object`: the first one up its prototype chain whose
    /// instance it is; `None` for an object without a prototype.
    fn constructor_name(
        &mut self,
        object: Gc,
        view: &ObjectView,
        depth: usize,
    ) -> JsResult<Option<String>> {
        let value = Value::Object(object);
        let key = self.rt.key("constructor");
        let mut at = Some(object);
        let mut hops = 0;
        while let Some(holder) = at {
            // A proxy in the chain would run its traps.
            if matches!(
                self.rt.object_view(&Value::Object(holder)),
                Some(ObjectView::Proxy(_))
            ) || hops == 1000
            {
                break;
            }
            hops += 1;
            self.keep(&Value::Object(holder));
            if let Some(constructor) = Self::attempt(self.rt.get_own_property(holder, key))?
                .flatten()
                .and_then(|d| d.value)
                && let Value::Object(function) = constructor
                && self.rt.is_callable(&constructor)
                && self.kept(&constructor)
                && let Some(name) = self.read_text(function, "name")?
                && !name.is_empty()
                && Self::attempt(self.rt.ordinary_has_instance(&constructor, &value))? == Some(true)
            {
                return Ok(Some(escape_controls(&name, false)));
            }
            at = self.rt.get_prototype_of(holder)?;
        }
        let Some(prototype) = self.rt.get_prototype_of(object)? else {
            return Ok(None);
        };
        let name = Self::fallback_name(view);
        if self.too_deep(depth) {
            return Ok(Some(format!("{name} <Complex prototype>")));
        }
        let above = Value::Object(prototype);
        self.keep(&above);
        let view = self.view(&above);
        let prototype = match self.constructor_name(prototype, &view, depth + 1)? {
            Some(name) => name,
            // Only its head: its properties are too deep to be shown.
            None => self.value(&above, self.options.depth.saturating_add(1))?,
        };
        Ok(Some(format!("{name} <{prototype}>")))
    }

    /// The built-in type of an object without a constructor.
    const fn fallback_name(view: &ObjectView) -> &'static str {
        match view {
            ObjectView::Array { .. } => "Array",
            ObjectView::Function { .. } => "Function",
            ObjectView::Error => "Error",
            ObjectView::Date(_) => "Date",
            ObjectView::RegExp { .. } => "RegExp",
            ObjectView::Map(_) => "Map",
            ObjectView::Set(_) => "Set",
            ObjectView::WeakMap => "WeakMap",
            ObjectView::WeakSet => "WeakSet",
            ObjectView::Promise(_) => "Promise",
            ObjectView::Namespace => "Module",
            ObjectView::ArrayBuffer { shared: true, .. } => "SharedArrayBuffer",
            ObjectView::ArrayBuffer { .. } => "ArrayBuffer",
            ObjectView::TypedArray { name, .. } => name,
            ObjectView::DataView => "DataView",
            _ => "Object",
        }
    }

    /// `object[Symbol.toStringTag]`, unless it is empty or an own enumerable property (which is
    /// shown as one).
    fn tag(&mut self, object: Gc) -> JsResult<String> {
        let key = PropertyKey::Atom(bmux_js::atoms::symbols::TO_STRING_TAG);
        if Self::attempt(self.rt.get_own_property(object, key))?
            .flatten()
            .is_some_and(|d| d.enumerable == Some(true))
        {
            return Ok(String::new());
        }
        Ok(match Self::attempt(self.rt.get(object, key))? {
            Some(Value::String(s)) => escape_controls(&self.rt.string_text(s), false),
            _ => String::new(),
        })
    }

    /// The own enumerable keys of `object`, strings first; without array indices when
    /// `named_only`.
    fn keys(&mut self, object: Gc, named_only: bool) -> JsResult<Vec<PropertyKey>> {
        let mut keys = Vec::new();
        for key in Self::attempt(self.rt.own_property_keys(object))?.unwrap_or_default() {
            if named_only && matches!(key, PropertyKey::Index(_)) {
                continue;
            }
            match self.rt.get_own_property(object, key) {
                Ok(Some(d)) if d.enumerable == Some(true) => keys.push(key),
                // A binding of a module that has not run yet.
                Err(Throw::Value(_)) => keys.push(key),
                Ok(_) => {}
                Err(stop) => return Err(stop),
            }
        }
        Ok(keys)
    }

    #[allow(clippy::too_many_lines)] // One arm per built-in type.
    fn object(&mut self, object: Gc, view: &ObjectView, depth: usize) -> JsResult<String> {
        let this = Value::Object(object);
        let constructor = self.constructor_name(object, view, depth)?;
        let constructor = constructor.as_deref();
        let tag = self.tag(object)?;
        let fallback = Self::fallback_name(view);
        let prefix = |size: &str| prefix(constructor, &tag, fallback, size);
        let mut frame = Frame {
            base: String::new(),
            open: "{".to_string(),
            close: "}",
            entries: Entries::Object,
        };
        let indexed = matches!(
            view,
            ObjectView::Array { .. }
                | ObjectView::TypedArray { .. }
                | ObjectView::Boxed(Value::String(_))
        );
        let mut keys = self.keys(object, indexed)?;
        let too_deep = self.too_deep(depth);
        let bare = keys.is_empty();
        match view {
            ObjectView::Array { length } => {
                let prefix = if constructor == Some("Array") && tag.is_empty() {
                    String::new()
                } else {
                    prefix(&format!("({length})"))
                };
                frame.open = format!("{prefix}[");
                frame.close = "]";
                frame.entries = Entries::Array;
                if *length == 0 && bare {
                    return Ok(format!("{prefix}[]"));
                }
            }
            ObjectView::TypedArray { length, .. } => {
                frame.open = format!("{}[", prefix(&format!("({length})")));
                frame.close = "]";
                frame.entries = Entries::Array;
                if *length == 0 && bare {
                    return Ok(format!("{}]", frame.open));
                }
            }
            ObjectView::Set(values) => {
                frame.open = format!("{}{{", prefix(&format!("({})", values.len())));
                if values.is_empty() && bare {
                    return Ok(format!("{}}}", frame.open));
                }
            }
            ObjectView::Map(entries) => {
                frame.open = format!("{}{{", prefix(&format!("({})", entries.len())));
                if entries.is_empty() && bare {
                    return Ok(format!("{}}}", frame.open));
                }
            }
            ObjectView::CollectionIterator { set, pairs, .. } => {
                let kind = if *set { "Set" } else { "Map" };
                let what = if *pairs { "Entries" } else { "Iterator" };
                let own = format!("{kind} Iterator");
                frame.open = if tag == own || tag.is_empty() {
                    format!("[{kind} {what}] {{")
                } else {
                    format!("[{tag}] [{kind} {what}] {{")
                };
            }
            ObjectView::Function {
                class,
                generator,
                asynchronous,
                ..
            } => {
                frame.base = if *class {
                    self.class_base(object, constructor, &tag)?
                } else {
                    self.function_base(object, constructor, &tag, *generator, *asynchronous)?
                };
                if bare {
                    return Ok(frame.base);
                }
            }
            ObjectView::Arguments => {
                frame.open = "[Arguments] {".to_string();
                if bare {
                    return Ok("[Arguments] {}".to_string());
                }
            }
            ObjectView::RegExp { source, flags } => {
                let own = prefix("");
                let own = if own == "RegExp " { "" } else { &own };
                frame.base = format!("{own}/{}/{flags}", escape_controls(source, false));
                if bare || too_deep {
                    return Ok(frame.base);
                }
            }
            ObjectView::Date(time) => {
                let own = prefix("");
                let own = if own == "Date " { "" } else { &own };
                let date = if time.is_nan() {
                    "Invalid Date".to_string()
                } else {
                    iso_date(*time)
                };
                frame.base = format!("{own}{date}");
                if bare {
                    return Ok(frame.base);
                }
            }
            ObjectView::Error => {
                frame.base = self.error(object, constructor, &tag, &mut keys)?;
                if keys.is_empty() {
                    return Ok(frame.base);
                }
            }
            ObjectView::Boxed(primitive) => {
                let kind = match primitive {
                    Value::Number(_) => "Number",
                    Value::String(_) => "String",
                    Value::Bool(_) => "Boolean",
                    Value::BigInt(_) => "BigInt",
                    _ => "Symbol",
                };
                let mut text = format!("[{kind}");
                match constructor {
                    None => text.push_str(" (null prototype)"),
                    Some(name) if name != kind => {
                        let _ = write!(text, " ({name})");
                    }
                    Some(_) => {}
                }
                let _ = write!(text, ": {}]", self.primitive(primitive));
                if !tag.is_empty() && Some(tag.as_str()) != constructor {
                    let _ = write!(text, " [{tag}]");
                }
                frame.base = text;
                if bare {
                    return Ok(frame.base);
                }
            }
            ObjectView::Ordinary | ObjectView::Proxy(_) if constructor == Some("Object") => {
                if !tag.is_empty() {
                    frame.open = format!("{}{{", prefix(""));
                }
                if bare {
                    return Ok(format!("{}}}", frame.open));
                }
            }
            ObjectView::Ordinary | ObjectView::Proxy(_) => {
                frame.open = format!("{}{{", prefix(""));
                if bare {
                    return Ok(format!("{}}}", frame.open));
                }
            }
            ObjectView::WeakMap
            | ObjectView::WeakSet
            | ObjectView::Promise(_)
            | ObjectView::Namespace
            | ObjectView::ArrayBuffer { .. }
            | ObjectView::DataView => frame.open = format!("{}{{", prefix("")),
        }
        if too_deep || self.written > MAX_TEXT {
            let name = prefix("");
            let name = name.trim_end();
            return Ok(if constructor.is_some() {
                format!("[{name}]")
            } else {
                name.to_string()
            });
        }
        let depth = depth + 1;
        self.seen.push(object);
        self.current_depth = depth;
        let mut output = self.contents(&this, object, view, depth)?;
        for key in keys {
            output.push(self.property(object, key, depth, frame.entries)?);
        }
        self.seen.pop();
        if let Some(at) = self.circular.iter().position(|o| *o == object) {
            let reference = format!("<ref *{}>", at + 1);
            frame.base = if frame.base.is_empty() {
                reference
            } else {
                format!("{reference} {}", frame.base)
            };
        }
        let numbers = match view {
            ObjectView::TypedArray { .. } => true,
            ObjectView::Array { .. } => self.only_numbers(object, output.len()),
            _ => false,
        };
        let text = self.layout(output, &frame, depth, numbers);
        self.written += text.len();
        Ok(text)
    }

    /// Whether the first `count` elements of an array are numbers (which are then aligned to
    /// the right in columns).
    fn only_numbers(&mut self, object: Gc, count: usize) -> bool {
        (0..u32::try_from(count).unwrap_or(u32::MAX)).all(|i| {
            matches!(
                self.rt.get_own_property(object, PropertyKey::Index(i)),
                Ok(Some(d)) if matches!(d.value, Some(Value::Number(_) | Value::BigInt(_)))
            )
        })
    }

    /// The entries that are not properties: elements, a map's pairs, a promise's state.
    fn contents(
        &mut self,
        this: &Value,
        object: Gc,
        view: &ObjectView,
        depth: usize,
    ) -> JsResult<Vec<String>> {
        Ok(match view {
            ObjectView::Array { length } => self.elements(object, *length, depth)?,
            ObjectView::TypedArray { length, .. } => {
                let shown = (*length).min(self.options.max_entries);
                let mut output = Vec::with_capacity(shown);
                for i in 0..shown {
                    let key = PropertyKey::Index(u32::try_from(i).unwrap_or(u32::MAX));
                    let element = self.rt.get(object, key)?;
                    output.push(self.primitive(&element));
                }
                if *length > shown {
                    output.push(more(length - shown));
                }
                output
            }
            ObjectView::Set(values) => self.set_values(values.iter(), values.len(), depth)?,
            ObjectView::Map(entries) => self.map_entries(entries, depth)?,
            ObjectView::CollectionIterator { pairs, entries, .. } => {
                if *pairs {
                    for (key, value) in entries {
                        self.keep(key);
                        self.keep(value);
                    }
                    self.indentation += 2;
                    let mut output = Vec::new();
                    for (key, value) in entries.iter().take(self.options.max_entries) {
                        let pair = vec![self.value(key, depth)?, self.value(value, depth)?];
                        let frame = Frame {
                            base: String::new(),
                            open: "[".to_string(),
                            close: "]",
                            entries: Entries::Array,
                        };
                        output.push(self.layout(pair, &frame, depth, false));
                    }
                    self.indentation -= 2;
                    if entries.len() > output.len() {
                        output.push(more(entries.len() - output.len()));
                    }
                    output
                } else {
                    self.set_values(entries.iter().map(|(k, _)| k), entries.len(), depth)?
                }
            }
            ObjectView::WeakMap | ObjectView::WeakSet => vec!["<items unknown>".to_string()],
            ObjectView::Promise(state) => {
                let (label, value) = match state {
                    SettledState::Pending => return Ok(vec!["<pending>".to_string()]),
                    SettledState::Fulfilled(value) => ("", value),
                    SettledState::Rejected(reason) => ("<rejected> ", reason),
                };
                self.indentation += 2;
                let text = self.value(value, depth)?;
                self.indentation -= 2;
                vec![format!("{label}{text}")]
            }
            ObjectView::ArrayBuffer { detached, .. } => {
                let mut output = Vec::new();
                let bytes = self.rt.view_bytes(this).unwrap_or_default();
                if *detached {
                    output.push("(detached)".to_string());
                } else {
                    let shown = bytes.len().min(self.options.max_entries);
                    let hex: Vec<String> =
                        bytes[..shown].iter().map(|b| format!("{b:02x}")).collect();
                    let mut hex = hex.join(" ");
                    let left = bytes.len() - shown;
                    if left > 0 {
                        let s = if left == 1 { "" } else { "s" };
                        let _ = write!(hex, " ... {left} more byte{s}");
                    }
                    output.push(format!("[Uint8Contents]: <{hex}>"));
                }
                output.push(format!("[byteLength]: {}", bytes.len()));
                output
            }
            ObjectView::DataView => {
                let mut output = Vec::new();
                for name in ["byteLength", "byteOffset", "buffer"] {
                    let value = self.read(object, name)?.unwrap_or_default();
                    self.indentation += 2;
                    let text = self.value(&value, depth)?;
                    self.indentation -= 2;
                    output.push(format!("[{name}]: {text}"));
                }
                output
            }
            _ => Vec::new(),
        })
    }

    fn set_values<'v>(
        &mut self,
        values: impl Iterator<Item = &'v Value> + Clone,
        count: usize,
        depth: usize,
    ) -> JsResult<Vec<String>> {
        let shown = values.take(self.options.max_entries);
        shown.clone().for_each(|v| self.keep(v));
        self.indentation += 2;
        let mut output = Vec::new();
        for value in shown {
            output.push(self.value(value, depth)?);
        }
        self.indentation -= 2;
        if count > output.len() {
            output.push(more(count - output.len()));
        }
        Ok(output)
    }

    fn map_entries(&mut self, entries: &[(Value, Value)], depth: usize) -> JsResult<Vec<String>> {
        let shown = &entries[..entries.len().min(self.options.max_entries)];
        for (key, value) in shown {
            self.keep(key);
            self.keep(value);
        }
        self.indentation += 2;
        let mut output = Vec::new();
        for (key, value) in shown {
            let key = self.value(key, depth)?;
            let value = self.value(value, depth)?;
            output.push(format!("{key} => {value}"));
        }
        self.indentation -= 2;
        if entries.len() > shown.len() {
            output.push(more(entries.len() - shown.len()));
        }
        Ok(output)
    }

    /// An array's elements, with runs of holes as one entry.
    fn elements(&mut self, object: Gc, length: u32, depth: usize) -> JsResult<Vec<String>> {
        let most = self.options.max_entries;
        let mut output = Vec::new();
        let mut index = 0;
        // The indices that exist, read once a hole shows up.
        let mut present = None;
        while index < length && output.len() < most {
            let key = PropertyKey::Index(index);
            if self.rt.get_own_property(object, key)?.is_some() {
                output.push(self.property(object, key, depth, Entries::Array)?);
                index += 1;
                continue;
            }
            let present = match &mut present {
                Some(present) => present,
                none => {
                    let keys = self.rt.own_property_keys(object)?;
                    let indices = keys.into_iter().filter_map(|k| match k {
                        PropertyKey::Index(i) => Some(i),
                        PropertyKey::Atom(_) => None,
                    });
                    none.insert(indices)
                }
            };
            let next = present.find(|i| *i > index).unwrap_or(length);
            output.push(empty_items(u64::from(next - index)));
            index = next;
        }
        if index < length {
            output.push(more((length - index) as usize));
        }
        Ok(output)
    }

    /// A property as `name: value`, or its value alone for an array's element.
    fn property(
        &mut self,
        object: Gc,
        key: PropertyKey,
        depth: usize,
        entries: Entries,
    ) -> JsResult<String> {
        let descriptor = match self.rt.get_own_property(object, key) {
            Ok(d) => d.unwrap_or_default(),
            Err(Throw::Value(_)) => {
                let name = self.key_name(key);
                return Ok(format!("{name}: <uninitialized>"));
            }
            Err(stop) => return Err(stop),
        };
        let accessor = |f: &Option<Value>| f.as_ref().is_some_and(|f| !f.is_undefined());
        let text = match (accessor(&descriptor.get), accessor(&descriptor.set)) {
            (true, true) => "[Getter/Setter]".to_string(),
            (true, false) => "[Getter]".to_string(),
            (false, true) => "[Setter]".to_string(),
            (false, false) => {
                self.indentation += 2;
                let text = self.value(&descriptor.value.unwrap_or_default(), depth)?;
                self.indentation -= 2;
                text
            }
        };
        if entries == Entries::Array && matches!(key, PropertyKey::Index(_)) {
            return Ok(text);
        }
        let mut name = self.key_name(key);
        if descriptor.enumerable == Some(false) {
            name = format!("[{name}]");
        }
        Ok(format!("{name}: {text}"))
    }

    fn key_name(&mut self, key: PropertyKey) -> String {
        match self.rt.key_string(key) {
            Some(name) if name == "__proto__" => "['__proto__']".to_string(),
            Some(name) if is_plain_name(&name) => name,
            Some(name) => quote(&name.encode_utf16().collect::<Vec<_>>()),
            None => {
                let PropertyKey::Atom(symbol) = key else {
                    return String::new();
                };
                let name = self.rt.display_value(&Value::Symbol(symbol));
                let mut out = String::new();
                escape_units(&name.encode_utf16().collect::<Vec<_>>(), true, &mut out);
                out
            }
        }
    }

    fn function_base(
        &mut self,
        object: Gc,
        constructor: Option<&str>,
        tag: &str,
        generator: bool,
        asynchronous: bool,
    ) -> JsResult<String> {
        let kind = match (asynchronous, generator) {
            (true, true) => "AsyncGeneratorFunction",
            (true, false) => "AsyncFunction",
            (false, true) => "GeneratorFunction",
            (false, false) => "Function",
        };
        let mut base = format!("[{kind}");
        if constructor.is_none() {
            base.push_str(" (null prototype)");
        }
        match self.read(object, "name")? {
            Some(Value::String(name)) => {
                let name = self.rt.string_text(name);
                if name.is_empty() {
                    base.push_str(" (anonymous)");
                } else {
                    let _ = write!(base, ": {}", escape_controls(&name, false));
                }
            }
            Some(name) if !name.is_object() => {
                let _ = write!(base, ": {}", self.primitive(&name));
            }
            _ => base.push_str(" (anonymous)"),
        }
        base.push(']');
        if let Some(name) = constructor.filter(|c| *c != kind) {
            let _ = write!(base, " {name}");
        }
        if !tag.is_empty() && constructor != Some(tag) {
            let _ = write!(base, " [{tag}]");
        }
        Ok(base)
    }

    fn class_base(&mut self, object: Gc, constructor: Option<&str>, tag: &str) -> JsResult<String> {
        let name_key = self.rt.key("name");
        let own = self.rt.get_own_property(object, name_key)?.is_some();
        let name = if own {
            self.read_text(object, "name")?.unwrap_or_default()
        } else {
            String::new()
        };
        let mut base = if name.is_empty() {
            "[class (anonymous)".to_string()
        } else {
            format!("[class {}", escape_controls(&name, false))
        };
        if let Some(name) = constructor.filter(|c| *c != "Function") {
            let _ = write!(base, " [{name}]");
        }
        if !tag.is_empty() && constructor != Some(tag) {
            let _ = write!(base, " [{tag}]");
        }
        if constructor.is_none() {
            base.push_str(" extends [null prototype]");
        } else if let Some(parent) = self.rt.get_prototype_of(object)?
            && self.kept(&Value::Object(parent))
            && let Some(name) = self.read_text(parent, "name")?
            && !name.is_empty()
        {
            let _ = write!(base, " extends {}", escape_controls(&name, false));
        }
        base.push(']');
        Ok(base)
    }

    /// An error's stack trace, or `[Name: message]` without one. Takes the keys it covers out
    /// of `keys` and adds the hidden ones worth showing.
    fn error(
        &mut self,
        object: Gc,
        constructor: Option<&str>,
        tag: &str,
        keys: &mut Vec<PropertyKey>,
    ) -> JsResult<String> {
        let name = self.read_text(object, "name")?;
        let message = self.read_text(object, "message")?;
        let stack = self
            .read_text(object, "stack")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let name = name.as_deref().unwrap_or("Error");
                match message.as_deref() {
                    None | Some("") => name.to_string(),
                    Some(message) if name.is_empty() => message.to_string(),
                    Some(message) => format!("{name}: {message}"),
                }
            });
        for (covered, text) in [
            ("stack", None),
            ("message", message.as_deref()),
            ("name", name.as_deref()),
        ] {
            if text.is_none_or(|t| stack.contains(t)) {
                let key = self.rt.key(covered);
                keys.retain(|k| *k != key);
            }
        }
        let cause = self.rt.key("cause");
        if !keys.contains(&cause) && self.rt.get_own_property(object, cause)?.is_some() {
            keys.push(cause);
        }
        let errors = self.rt.key("errors");
        if !keys.contains(&errors)
            && let Some(list) = self
                .rt
                .get_own_property(object, errors)?
                .and_then(|d| d.value)
            && self.rt.is_array_object(&list)
        {
            keys.push(errors);
        }
        let name = name.unwrap_or_else(|| "Error".to_string());
        let stack = name_class(stack, constructor, &name, tag);
        // The frames start after the message, which may look like one.
        let from = message
            .as_deref()
            .filter(|m| !m.is_empty())
            .and_then(|m| stack.find(m).map(|at| at + m.len()))
            .unwrap_or(0);
        let mut text = match stack[from..].find("\n    at") {
            None => format!("[{stack}]"),
            Some(at) => {
                let (head, frames) = stack.split_at(from + at);
                let frames = self.frames(object, frames)?;
                format!("{head}{frames}")
            }
        };
        text = escape_controls(&text, true);
        if self.indentation > 0 {
            text = text.replace('\n', &format!("\n{}", " ".repeat(self.indentation)));
        }
        Ok(text)
    }

    /// `frames` without those the error's cause ends with too.
    fn frames(&mut self, object: Gc, frames: &str) -> JsResult<String> {
        let Some(Value::Object(cause)) = self.read(object, "cause")? else {
            return Ok(frames.to_string());
        };
        if !matches!(
            self.rt.object_view(&Value::Object(cause)),
            Some(ObjectView::Error)
        ) {
            return Ok(frames.to_string());
        }
        let Some(stack) = self.read_text(cause, "stack")? else {
            return Ok(frames.to_string());
        };
        let Some(at) = stack.find("\n    at") else {
            return Ok(frames.to_string());
        };
        let mut own: Vec<&str> = frames[1..].split('\n').collect();
        let other: Vec<&str> = stack[at + 1..].split('\n').collect();
        let common = own.iter().enumerate().find_map(|(i, _)| {
            (0..other.len()).find_map(|j| {
                let length = own[i..]
                    .iter()
                    .zip(&other[j..])
                    .take_while(|(a, b)| a == b)
                    .count();
                (length > 3).then_some((i, length))
            })
        });
        if let Some((at, length)) = common {
            let skipped = length - 2;
            let note = format!("    ... {skipped} lines matching cause stack trace ...");
            own.splice(at + 1..at + 1 + skipped, [note.as_str()]);
            return Ok(format!("\n{}", own.join("\n")));
        }
        Ok(frames.to_string())
    }

    /// Joins an object's entries: on one line when they are short and hold no deep nesting, in
    /// columns for long arrays, and otherwise one to a line.
    fn layout(&self, output: Vec<String>, frame: &Frame, depth: usize, numbers: bool) -> String {
        let entries = output.len();
        let output = if frame.entries == Entries::Array && entries > 6 {
            self.columns(output, numbers)
        } else {
            output
        };
        let base = if frame.base.is_empty() {
            String::new()
        } else {
            format!("{} ", frame.base)
        };
        if self.current_depth - depth < COMPACT && entries == output.len() {
            let start =
                output.len() + self.indentation + units(&frame.open) + units(&frame.base) + 10;
            let total = output.iter().map(|e| units(e)).sum::<usize>() + output.len() + start;
            if total <= self.options.break_length
                && !frame.base.contains('\n')
                && !output.iter().any(|e| e.contains('\n'))
            {
                return format!("{base}{} {} {}", frame.open, output.join(", "), frame.close);
            }
        }
        let indentation = format!("\n{}", " ".repeat(self.indentation));
        format!(
            "{base}{}{indentation}  {}{indentation}{}",
            frame.open,
            output.join(&format!(",{indentation}  ")),
            frame.close
        )
    }

    /// Puts the entries of a long array in columns when they are of similar length.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )] // Counts of at most a few hundred entries, as in Node.
    fn columns(&self, output: Vec<String>, numbers: bool) -> Vec<String> {
        // The note about entries left out is not one of them.
        let count = if output.len() > self.options.max_entries {
            output.len() - 1
        } else {
            output.len()
        };
        let widths: Vec<usize> = output[..count].iter().map(|e| width(e)).collect();
        let total: usize = widths.iter().map(|w| w + 2).sum();
        let longest = widths.iter().copied().max().unwrap_or(0);
        let column = longest + 2;
        let break_length = self.options.break_length;
        if column * 3 + self.indentation >= break_length
            || (total as f64 / column as f64 <= 5.0 && longest > 6)
        {
            return output;
        }
        let bias = (column as f64 - total as f64 / output.len() as f64).sqrt();
        let biased = (column as f64 - 3.0 - bias).max(1.0);
        let columns = ((2.5 * biased * count as f64).sqrt() / biased).round() as usize;
        let columns = columns
            .min((break_length - self.indentation) / column)
            .min(COMPACT * 4)
            .min(15);
        if columns <= 1 {
            return output;
        }
        let column_widths: Vec<usize> = (0..columns)
            .map(|c| {
                let longest = widths.iter().skip(c).step_by(columns).max();
                longest.copied().unwrap_or(0) + 2
            })
            .collect();
        let mut rows: Vec<String> = Vec::with_capacity(count / columns + 2);
        for (row, cells) in output[..count].chunks(columns).enumerate() {
            let mut line = String::new();
            for (i, cell) in cells.iter().enumerate() {
                let own = widths[row * columns + i];
                let last = i + 1 == cells.len();
                if numbers {
                    line.push_str(&" ".repeat(column_widths[i] - 2 - own));
                }
                line.push_str(cell);
                if !last {
                    line.push_str(", ");
                    if !numbers {
                        line.push_str(&" ".repeat(column_widths[i] - 2 - own));
                    }
                }
            }
            rows.push(line);
        }
        rows.extend(output.into_iter().skip(count));
        rows
    }
}

/// What goes before an object's brace: its constructor's name, its size and its tag when that
/// says something else.
fn prefix(constructor: Option<&str>, tag: &str, fallback: &str, size: &str) -> String {
    let Some(name) = constructor else {
        return if !tag.is_empty() && fallback != tag {
            format!("[{fallback}{size}: null prototype] [{tag}] ")
        } else {
            format!("[{fallback}{size}: null prototype] ")
        };
    };
    let mut out = format!("{name}{size} ");
    if !tag.is_empty() {
        // `Foo` says what the tag of a `FooBar` does, unless another word goes on there.
        let covered = name.find(tag).is_some_and(|at| {
            name[at + tag.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_lowercase() && c.is_alphabetic())
        });
        if !covered {
            let _ = write!(out, "[{tag}] ");
        }
    }
    out
}

/// `stack` with the class of the error in its first line when its `name` says less.
fn name_class(stack: String, constructor: Option<&str>, name: &str, tag: &str) -> String {
    let after = stack.strip_prefix(name);
    let regular = name.ends_with("Error")
        && after.is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '\n']));
    if constructor.is_some() && !regular {
        return stack;
    }
    let (fallback, length) = if constructor.is_some() {
        ("Error", name.len())
    } else {
        // Without a constructor the stack's own first word is what there is.
        let end = stack.find([':', '\n']).unwrap_or(stack.len());
        let word = &stack[..end];
        if word.starts_with(|c: char| c.is_ascii_uppercase()) {
            (word, end)
        } else {
            ("Error", 0)
        }
    };
    let class = prefix(constructor, tag, fallback, "");
    let class = class.trim_end();
    if name == class {
        return stack;
    }
    if class.contains(name) {
        return if length == 0 {
            format!("{class}: {stack}")
        } else {
            format!("{class}{}", &stack[length..])
        };
    }
    format!("{class} [{name}]{}", &stack[length..])
}

/// `Date.prototype.toISOString` of a valid time.
#[allow(clippy::cast_possible_truncation)] // Dates are within 8.64e15 milliseconds.
fn iso_date(time: f64) -> String {
    let ms = time as i64;
    let (days, ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil date from days since 1970-01-01, in eras of 400 years starting in March.
    let days = days + 719_468;
    let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day_of_month = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    let year = match year {
        0..=9999 => format!("{year:04}"),
        10_000.. => format!("+{year:06}"),
        _ => format!("-{:06}", -year),
    };
    format!(
        "{year}-{month:02}-{day_of_month:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::{escape_controls, iso_date, quote};

    fn quoted(text: &str) -> String {
        quote(&text.encode_utf16().collect::<Vec<_>>())
    }

    #[test]
    fn strings_choose_their_quotes_and_escape_controls() {
        assert_eq!(quoted("a"), "'a'");
        assert_eq!(quoted("it's"), "\"it's\"");
        assert_eq!(quoted("it's \"x\""), "`it's \"x\"`");
        assert_eq!(quoted("'\"`"), "'\\'\"`'");
        assert_eq!(quoted("\x1b[31m\n\u{9b}\\"), "'\\x1B[31m\\n\\x9B\\\\'");
        assert_eq!(quote(&[0xd83d, 0x61]), "'\\ud83da'");
    }

    #[test]
    fn controls_become_escapes() {
        assert_eq!(escape_controls("a\n\x07\u{85}", true), "a\n\\x07\\x85");
        assert_eq!(escape_controls("a\n\t", false), "a\\n\\t");
    }

    #[test]
    fn dates_are_iso() {
        assert_eq!(iso_date(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_date(951_782_400_123.0), "2000-02-29T00:00:00.123Z");
        assert_eq!(iso_date(-1.0), "1969-12-31T23:59:59.999Z");
        assert_eq!(
            iso_date(253_402_300_800_000.0),
            "+010000-01-01T00:00:00.000Z"
        );
        assert_eq!(
            iso_date(-62_198_755_200_000.0),
            "-000001-01-01T00:00:00.000Z"
        );
    }
}
