//! Elements (JSX), which become calls as `tsc` makes them.
//!
//! What is generated stands where the punctuation of the element was, so everything between it
//! stays on its line. Only the key of an element moves: the automatic runtime gets it after the
//! children.

use std::fmt::Write as _;

use crate::comments::Comments;
use crate::element_text;
use crate::lexer::{Kind, Lexer, Token, is_line_end, is_name_part};
use crate::parser::{Parsed, Parser, fail};
use crate::{ElementRuntime, Options, SyntaxError};

/// What elements call.
#[derive(Debug, Clone, Copy)]
enum Runtime<'a> {
    Classic {
        factory: &'a str,
        fragment: &'a str,
    },
    Automatic {
        /// The package of the functions.
        package: &'a str,
        development: bool,
    },
}

/// A name that generated code uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    Jsx,
    Jsxs,
    JsxDev,
    Fragment,
    CreateElement,
    /// The constant with the name of the file.
    FileName,
}

const FUNCTIONS: [&str; 6] = [
    "jsx",
    "jsxs",
    "jsxDEV",
    "Fragment",
    "createElement",
    "jsxFileName",
];

/// A place in the source: its offset, and its line and column from 0.
type Place = (usize, usize, usize);

#[derive(Debug)]
pub struct ElementState<'a> {
    runtime: Runtime<'a>,
    /// Functions that were called, each time.
    pub calls: Vec<Function>,
    /// What [`FUNCTIONS`] are called, where that is known.
    names: [Option<String>; FUNCTIONS.len()],
    /// The places that were asked for, in the order of the source.
    places: Vec<Place>,
}

/// Whether text is a name or names with points between them.
fn is_path(text: &str) -> bool {
    text.split('.').all(|name| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(is_name_part)
    })
}

impl<'a> ElementState<'a> {
    pub fn new(source: &'a str, options: &'a Options) -> Option<Self> {
        let elements = options.elements.as_ref()?;
        let comments = Comments::read(source, Lexer::new(source).at);
        let runtime = comments.runtime.unwrap_or_default();
        let package = comments
            .import_source
            .or(elements.import_source.as_deref())
            .filter(|package| !package.is_empty());
        let automatic = runtime == "automatic"
            || package.is_some()
            || elements.runtime != ElementRuntime::Classic;
        let path = |comment: Option<&'a str>, option: &'a Option<String>, default| {
            let comment = comment.filter(|path| is_path(path));
            let option = option.as_deref().filter(|path| is_path(path));
            comment.or(option).unwrap_or(default)
        };
        let runtime = if automatic && runtime != "classic" {
            Runtime::Automatic {
                package: package.unwrap_or("react"),
                development: elements.runtime == ElementRuntime::Development,
            }
        } else {
            Runtime::Classic {
                factory: path(comments.factory, &elements.factory, "React.createElement"),
                fragment: path(comments.fragment, &elements.fragment, "React.Fragment"),
            }
        };
        Some(Self {
            runtime,
            calls: Vec::new(),
            names: Default::default(),
            places: vec![(0, 0, 0)],
        })
    }

    /// Notes a use of a function; its name in the code, which is no other name of the source.
    fn call(&mut self, function: Function, source: &str) -> &str {
        self.calls.push(function);
        self.names[function as usize].get_or_insert_with(|| {
            let base = format!("_{}", FUNCTIONS[function as usize]);
            let mut name = base.clone();
            let mut number = 0;
            while has_name(source, &name) {
                number += 1;
                name = format!("{base}_{number}");
            }
            name
        })
    }

    /// The line and column of an offset, from 0.
    fn place(&mut self, source: &str, offset: usize) -> (usize, usize) {
        let after = self.places.partition_point(|place| place.0 <= offset);
        let (start, mut line, mut column) = self.places[after - 1];
        let text = &source[start..offset];
        let mut characters = text.chars().peekable();
        while let Some(c) = characters.next() {
            if is_line_end(c) && !(c == '\r' && characters.peek() == Some(&'\n')) {
                line += 1;
                column = 0;
            } else {
                column += c.len_utf16();
            }
        }
        if after == self.places.len() {
            self.places.push((offset, line, column));
        }
        (line, column)
    }
}

fn has_name(source: &str, name: &str) -> bool {
    source.match_indices(name).any(|(at, _)| {
        !source[..at].ends_with(is_name_part)
            && !source[at + name.len()..].starts_with(is_name_part)
    })
}

/// The name after a `<` or `</`.
#[derive(Debug)]
struct Tag {
    /// Without blanks: `a`, `a-b`, `a:b` or `a.b`.
    name: String,
    start: usize,
    end: usize,
}

/// The key of an element that does not go with its other attributes.
#[derive(Debug, Clone, Copy)]
enum ElementKey {
    /// It has no value.
    True,
    /// Where its attribute starts, and the start and end of its value.
    At(usize, (usize, usize)),
}

/// The object with the attributes of an element.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Object {
    #[default]
    None,
    /// It has a `{`, but no members.
    Open,
    Filled,
}

/// The attributes of an element so far.
#[derive(Debug, Default)]
struct Attributes {
    object: Object,
    key: Option<ElementKey>,
    /// Another object was spread, which may have a `key` too.
    spread: bool,
    /// `createElement` has to choose between the keys.
    create_element: bool,
}

impl Attributes {
    /// What comes before the next member.
    const fn separator(&mut self) -> &'static str {
        let separator = match self.object {
            Object::None => ", { ",
            Object::Open => "",
            Object::Filled => ", ",
        };
        self.object = Object::Filled;
        separator
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Children {
    count: usize,
    spread: bool,
}

/// How an object that is spread can be made part of the attributes.
struct SpreadObject {
    has_spread: bool,
    has_prototype: bool,
    is_empty: bool,
    /// The comma after its last member.
    comma: Option<usize>,
    open: usize,
    close: usize,
}

impl<'a> Parser<'a> {
    /// Reads an element. The next token is its last `>` then, since what comes after that may be
    /// text.
    pub fn element(&mut self) -> Parsed<()> {
        self.check_depth()?;
        let Some(runtime) = self.elements.as_ref().map(|elements| elements.runtime) else {
            return self.unexpected();
        };
        let start = self.token.start;
        self.bump()?;
        let mut tag = None;
        let mut attributes = Attributes::default();
        if !self.at(">") {
            let name = self.tag()?;
            if self.at_open_angle() && !self.is_javascript() {
                let start = self.token.start;
                self.type_arguments()?;
                self.erase(start);
            }
            let automatic = matches!(runtime, Runtime::Automatic { .. });
            while !(self.at(">") || self.at("/")) {
                self.attribute(automatic, &mut attributes)?;
            }
            tag = Some(name);
        }
        let head = self.token.start;
        let closed = self.eat("/")?;
        if !self.at(">") {
            return self.expected("'>'");
        }
        let head_end = self.token.end();
        let classic = match runtime {
            Runtime::Classic { .. } => true,
            Runtime::Automatic { .. } => attributes.create_element,
        };
        let (children, tail) = if closed {
            (Children::default(), (head, head_end))
        } else {
            let children = self.children(classic)?;
            (children, self.closing_tag(tag.as_ref(), start)?)
        };

        // What the `>` becomes, and what ends the call.
        let is_static = children.count > 1 || children.spread;
        let mut before = String::new();
        let mut after = String::new();
        if classic {
            before.push_str(if attributes.object == Object::None {
                ", null"
            } else {
                " }"
            });
        } else {
            let separator = if children.count > 0 || attributes.object == Object::None {
                attributes.separator()
            } else {
                ""
            };
            before.push_str(separator);
            if children.count > 0 {
                before.push_str("children: ");
                before.push_str(if is_static { "[" } else { "" });
                after.push_str(if is_static { "]" } else { "" });
            }
            after.push_str(" }");
        }
        if closed {
            before.push_str(&after);
            after = before;
        } else {
            self.edits.element(head, head_end, before);
        }
        self.end_call(tail, after, classic, is_static, &attributes, start);
        self.begin_call(runtime, tag.as_ref(), start, classic, is_static);
        Ok(())
    }

    /// Puts the end of the call in the place of the tag at `tail`.
    fn end_call(
        &mut self,
        tail: (usize, usize),
        mut text: String,
        classic: bool,
        is_static: bool,
        attributes: &Attributes,
        start: usize,
    ) {
        let development = if classic {
            None
        } else {
            self.development(start, is_static)
        };
        match attributes.key {
            _ if classic => {}
            Some(ElementKey::True) => text.push_str(", true"),
            Some(ElementKey::At(..)) => text.push_str(", "),
            None if development.is_some() => text.push_str(", void 0"),
            None => {}
        }
        let mut last = development.unwrap_or_default();
        last.push(')');
        if let Some(ElementKey::At(cut, value)) = attributes.key {
            self.edits.element(tail.0, tail.0, text);
            self.edits.move_for_element(cut, value, tail.0);
            self.edits.element(tail.0, tail.1, last);
        } else {
            self.edits.element(tail.0, tail.1, text + &last);
        }
    }

    /// What `jsxDEV` gets after the key.
    fn development(&mut self, start: usize, is_static: bool) -> Option<String> {
        let source = self.source;
        let elements = self.elements.as_mut()?;
        let Runtime::Automatic {
            development: true, ..
        } = elements.runtime
        else {
            return None;
        };
        let (line, column) = elements.place(source, start);
        let (line, column) = (line + 1, column + 1);
        let file = elements.call(Function::FileName, source);
        Some(format!(
            ", {is_static}, {{ fileName: {file}, lineNumber: {line}, columnNumber: {column} }}, this"
        ))
    }

    /// Puts the function and its first argument in the place of the `<` at `start`.
    fn begin_call(
        &mut self,
        runtime: Runtime<'a>,
        tag: Option<&Tag>,
        start: usize,
        classic: bool,
        is_static: bool,
    ) {
        let mut text = String::new();
        if self.source[..start].ends_with(is_name_part) {
            // `return<a/>`
            text.push(' ');
        }
        let mut argument = String::new();
        match runtime {
            Runtime::Classic { factory, fragment } => {
                text.push_str(factory);
                self.refer_to(factory);
                if tag.is_none() {
                    self.refer_to(fragment);
                    fragment.clone_into(&mut argument);
                }
            }
            Runtime::Automatic { development, .. } => {
                let Some(elements) = &mut self.elements else {
                    return;
                };
                if tag.is_none() {
                    elements
                        .call(Function::Fragment, self.source)
                        .clone_into(&mut argument);
                }
                let function = match (classic, development, is_static) {
                    (true, ..) => Function::CreateElement,
                    (_, true, _) => Function::JsxDev,
                    (.., true) => Function::Jsxs,
                    _ => Function::Jsx,
                };
                text.push_str(elements.call(function, self.source));
            }
        }
        text.push('(');
        text.push_str(&argument);
        self.edits.element(start, start + 1, text);
        if let Some(tag) = tag {
            let first = tag.name.split('.').next().unwrap_or_default();
            let is_name = first.len() == tag.name.len();
            // Of HTML, not a component.
            if is_name
                && tag.name != "this"
                && (tag.name.starts_with(|c: char| c.is_ascii_lowercase())
                    || tag.name.contains(['-', ':']))
            {
                let name = element_text::quoted(&tag.name);
                self.edits.element(tag.start, tag.end, name);
            } else if first != "this" {
                let name = &self.source[tag.start..tag.start + first.len()];
                self.references.push((name, tag.start));
            }
        }
    }

    fn refer_to(&mut self, path: &'a str) {
        let name = path.split('.').next().unwrap_or_default();
        self.references.push((name, usize::MAX));
    }

    /// `a`, `a-b`, or both parts of `a:b`.
    fn element_name(&mut self) -> Parsed<(Token<'a>, Option<Token<'a>>)> {
        let first = self.element_name_part()?;
        if !self.at(":") {
            return Ok((first, None));
        }
        self.bump()?;
        Ok((first, Some(self.element_name_part()?)))
    }

    fn element_name_part(&mut self) -> Parsed<Token<'a>> {
        if self.token.kind != Kind::Name {
            return self.expected("a name");
        }
        if self.token.text.contains('\\') {
            return fail("names in elements have no escapes", self.token.start);
        }
        self.token = self.lexer.element_name(self.token);
        self.bump()
    }

    fn tag(&mut self) -> Parsed<Tag> {
        let (first, second) = self.element_name()?;
        let mut name = first.text.to_owned();
        if let Some(second) = second {
            name.push(':');
            name.push_str(second.text);
        } else if !name.contains('-') {
            while self.eat(".")? {
                if self.token.kind != Kind::Name {
                    return self.expected("a name");
                }
                name.push('.');
                name.push_str(self.bump()?.text);
            }
        }
        Ok(Tag {
            name,
            start: first.start,
            end: self.previous_end,
        })
    }

    /// Reads one attribute. With the automatic runtime, its key goes to `attributes`.
    fn attribute(&mut self, automatic: bool, attributes: &mut Attributes) -> Parsed<()> {
        if self.at("{") {
            return self.spread_attribute(attributes);
        }
        let start = self.token.start;
        let (first, second) = self.element_name()?;
        let end = self.previous_end;
        let is_key = automatic && first.text == "key" && second.is_none();
        if is_key && attributes.spread {
            if attributes.key.is_some() {
                return fail("an element cannot have two keys", start);
            }
            attributes.create_element = true;
        }
        let moves = is_key && !attributes.create_element && attributes.key.is_none();
        if !moves {
            let mut text = attributes.separator().to_owned();
            if let Some(second) = second {
                let name = format!("{}:{}", first.text, second.text);
                text.push_str(&element_text::quoted(&name));
            } else if first
                .text
                .starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
                && first
                    .text
                    .chars()
                    .all(|c| c == '_' || c.is_ascii_alphanumeric())
            {
                text.push_str(first.text);
            } else {
                text.push_str(&element_text::quoted(first.text));
            }
            if !self.at("=") {
                text.push_str(": true");
            }
            self.edits.element(start, end, text);
        }
        if !self.at("=") {
            if moves {
                attributes.key = Some(ElementKey::True);
                self.edits.element(start, end, "");
            }
            return Ok(());
        }
        if !moves {
            let equals = self.token;
            self.edits.element(equals.start, equals.end(), ": ");
        }
        let value = self.attribute_value()?;
        if moves {
            attributes.key = Some(ElementKey::At(start, value));
        }
        Ok(())
    }

    /// The value after a `=`: where it starts and ends.
    fn attribute_value(&mut self) -> Parsed<(usize, usize)> {
        // Strings are not those of JavaScript, so the token after the `=` is not read as one.
        if let Some(string) = self.lexer.element_string()? {
            let content = &string.text[1..string.text.len() - 1];
            let text = element_text::attribute(content, string.start + 1)?;
            self.edits.element(string.start, string.end(), text);
            self.token = string;
            self.bump()?;
            return Ok((string.start, string.end()));
        }
        self.bump()?;
        let start = self.token.start;
        if self.at("{") {
            self.bump()?;
            let empty = self.at("}");
            let text = if empty { "true" } else { "" };
            self.edits.element(start, start + 1, text);
            if !empty {
                self.inside(Self::assignment)?;
            }
            self.closing_brace()?;
            self.bump()?;
        } else if self.at("<") {
            self.element()?;
            self.bump()?;
        } else {
            return self.expected("a string, '{' or an element");
        }
        Ok((start, self.previous_end))
    }

    /// Takes out the `}` that is next.
    fn closing_brace(&mut self) -> Parsed<()> {
        if !self.at("}") {
            return self.expected("'}'");
        }
        let close = self.token;
        self.edits.element(close.start, close.end(), "");
        Ok(())
    }

    /// `{...a}`
    fn spread_attribute(&mut self, attributes: &mut Attributes) -> Parsed<()> {
        let brace = self.token.start;
        self.bump()?;
        let dots = self.token;
        self.expect("...")?;
        let mut object = None;
        if self.at("{") && !self.no_type_arguments.contains(&self.token.start) {
            let mark = self.mark();
            object = self.spread_object()?;
            if object.is_none() {
                self.no_type_arguments.insert(mark.start());
                self.go_back(&mark);
            }
        }
        let was_read = object.is_some();
        if let Some(object) = object.filter(|object| !object.has_prototype) {
            attributes.spread |= object.has_spread;
            let mut text = "";
            if !object.is_empty {
                text = attributes.separator();
            } else if attributes.object == Object::None {
                text = ", { ";
                attributes.object = Object::Open;
            }
            self.edits.element(brace, brace + 1, text);
            self.edits.element(dots.start, dots.end(), "");
            for at in [Some(object.open), object.comma, Some(object.close)]
                .into_iter()
                .flatten()
            {
                self.edits.element(at, at + 1, "");
            }
        } else {
            attributes.spread = true;
            let text = attributes.separator();
            self.edits.element(brace, brace + 1, text);
            if !was_read {
                self.inside(Self::assignment)?;
            }
        }
        self.closing_brace()?;
        self.bump()?;
        Ok(())
    }

    /// Reads the object that `{...{a: 1}}` spreads. There is none if it is only a part of what is
    /// spread.
    fn spread_object(&mut self) -> Parsed<Option<SpreadObject>> {
        let mut object = SpreadObject {
            has_spread: false,
            has_prototype: false,
            is_empty: true,
            comma: None,
            open: self.token.start,
            close: 0,
        };
        self.expect("{")?;
        self.inside(|parser| {
            while !parser.at("}") {
                object.is_empty = false;
                object.has_spread |= parser.at("...");
                object.has_prototype |= matches!(
                    parser.token.text,
                    "__proto__" | "'__proto__'" | "\"__proto__\""
                ) && parser.peek().is(":");
                parser.property()?;
                object.comma = parser.at(",").then_some(parser.token.start);
                if !parser.eat(",")? {
                    break;
                }
            }
            Ok(())
        })?;
        object.close = self.token.start;
        self.expect("}")?;
        Ok(self.at("}").then_some(object))
    }

    /// Reads what is between the `>` that is the next token and a `</`.
    fn children(&mut self, classic: bool) -> Parsed<Children> {
        let mut children = Children::default();
        // The next child is an argument, or a member of an array.
        let separator = |children: &mut Children| {
            children.count += 1;
            if classic || children.count > 1 {
                ", "
            } else {
                ""
            }
        };
        loop {
            let start = self.lexer.at;
            let text = self.lexer.element_text()?;
            let end = self.lexer.at;
            if !text.is_empty() {
                let string = element_text::text(text, start)?;
                let string = string.map(|string| separator(&mut children).to_owned() + &string);
                self.edits.element(start, end, string.unwrap_or_default());
            }
            if self.lexer.is_at("</") {
                return Ok(children);
            }
            self.previous_end = end;
            self.token = self.lexer.next()?;
            if self.token.kind == Kind::End {
                return Ok(children);
            }
            if self.at("{") {
                self.bump()?;
                let mut text = "";
                if !self.at("}") {
                    text = separator(&mut children);
                    children.spread |= self.eat("...")?;
                    self.inside(Self::assignment)?;
                }
                self.edits.element(end, end + 1, text);
                self.closing_brace()?;
            } else {
                self.edits.element(end, end, separator(&mut children));
                self.element()?;
            }
        }
    }

    /// Reads the `</a>` of the element at `start`, whose place it returns.
    fn closing_tag(&mut self, tag: Option<&Tag>, start: usize) -> Parsed<(usize, usize)> {
        let name = tag.map_or("", |tag| &tag.name);
        let close = self.lexer.at;
        if !self.lexer.is_at("</") {
            return Err(SyntaxError {
                message: format!("<{name}> has no </{name}>").into(),
                offset: start,
                unfinished: true,
                too_deep: false,
                has_decorators: false,
            });
        }
        self.lexer.at += "</".len();
        self.previous_end = self.lexer.at;
        self.token = self.lexer.next()?;
        let found = if self.at(">") {
            String::new()
        } else {
            self.tag()?.name
        };
        if found != name {
            return fail(format!("expected </{name}> but found </{found}>"), close);
        }
        if !self.at(">") {
            return self.expected("'>'");
        }
        Ok((close, self.token.end()))
    }

    /// Imports the functions that elements call, and declares the name of the file.
    pub fn import_element_functions(&mut self, at: usize) {
        let Some(elements) = &self.elements else {
            return;
        };
        let options = self.options.elements.as_ref();
        let Runtime::Automatic {
            package,
            development,
        } = elements.runtime
        else {
            return;
        };
        let is_module = options.and_then(|options| options.is_module);
        let is_module = is_module.unwrap_or(self.is_module);
        let runtime = if development {
            "jsx-dev-runtime"
        } else {
            "jsx-runtime"
        };
        let mut from_runtime = Vec::new();
        let mut from_package = Vec::new();
        let mut file = None;
        for &function in &elements.calls {
            let list = match function {
                Function::FileName => {
                    file = elements.names[function as usize].as_deref();
                    continue;
                }
                Function::CreateElement => &mut from_package,
                _ => &mut from_runtime,
            };
            if !list.contains(&function) {
                list.push(function);
            }
        }
        let mut text = String::new();
        let first = elements
            .calls
            .iter()
            .find(|call| **call != Function::FileName);
        let mut imports = [
            (from_package, package.to_owned()),
            (from_runtime, format!("{package}/{runtime}")),
        ];
        // As `tsc` has it, what is used first comes last.
        if first == Some(&Function::CreateElement) {
            imports.reverse();
        }
        for (list, module) in imports {
            if list.is_empty() {
                continue;
            }
            let names: Vec<_> = list
                .into_iter()
                .map(|function| {
                    let name = elements.names[function as usize].as_deref();
                    let word = if is_module { " as " } else { ": " };
                    let function = FUNCTIONS[function as usize];
                    format!("{function}{word}{}", name.unwrap_or_default())
                })
                .collect();
            let names = names.join(", ");
            let module = element_text::quoted(&module);
            let _ = if is_module {
                write!(text, "import {{ {names} }} from {module}; ")
            } else {
                write!(text, "const {{ {names} }} = require({module}); ")
            };
        }
        if let Some(file) = file {
            let name = options.map_or("", |options| options.file_name.as_str());
            let name = element_text::quoted(name);
            let _ = write!(text, "const {file} = {name}; ");
        }
        if !text.is_empty() {
            self.edits.insert_first(at, text);
        }
    }
}
