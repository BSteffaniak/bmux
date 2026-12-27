//! What decorators, `accessor` and the kind of fields make of classes.
//!
//! Decorators of JavaScript are put into the computed names of their members, so they run when
//! they should, see the `this` they should, and stay where they are. A static block that comes
//! first calls them. Those of `experimentalDecorators` go after the class.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::class::{Class, ClassRole, Follows, Member, MemberKind, PrivateUse};
use crate::decorators::Decorator;
use crate::edit::{Part, TypeSource};
use crate::function::Signature;
use crate::lexer::Kind;
use crate::parser::{Parsed, Parser, ScopeKind, fail};

/// What decorators have to run before the next field gets its value: lists of functions.
#[derive(Debug, Default)]
struct Pending(Vec<String>);

/// How the names in a class are written.
struct Names {
    /// What its functions are called with.
    state: String,
    /// The class that decorators made.
    this: String,
    /// What a decorator is called on.
    receiver: String,
    prefix: String,
}

impl Names {
    fn new(prefix: String) -> Self {
        Self {
            state: format!("{prefix}c"),
            this: format!("{prefix}t"),
            receiver: format!("{prefix}r"),
            prefix,
        }
    }
}

/// The name of a member as code: what it is called, and how it is found in an object.
struct Key {
    value: String,
    access: String,
}

impl Key {
    fn of(member: &Member<'_>) -> Self {
        let text = member.name.text;
        match member.name.kind {
            Kind::String => Self {
                value: text.to_owned(),
                access: format!("[{text}]"),
            },
            Kind::Number => Self {
                value: format!("({text}) + \"\""),
                access: format!("[{text}]"),
            },
            _ => Self {
                value: format!("\"{text}\""),
                access: format!(".{text}"),
            },
        }
    }

    fn computed(name: String) -> Self {
        Self {
            access: format!("[{name}]"),
            value: name,
        }
    }
}

impl Member<'_> {
    fn is_private(&self) -> bool {
        self.name.kind == Kind::Private
    }

    fn is_computed(&self) -> bool {
        self.name.is("[")
    }

    const fn static_word(&self) -> &'static str {
        if self.is_static { "static " } else { "" }
    }
}

impl<'a> Parser<'a> {
    /// Changes a class once all of it is known. What is from `suspends` and `private_uses` on
    /// was found in it.
    pub fn finish_class(
        &mut self,
        mut class: Class<'a>,
        suspends: usize,
        private_uses: usize,
    ) -> Parsed<()> {
        let private_uses = self.private_uses.split_off(private_uses);
        let accessors = class
            .members
            .iter()
            .any(|member| member.kind == MemberKind::Accessor);
        let has_decorators = !class.decorators.is_empty()
            || class.members.iter().any(Member::has_decorators)
            || class
                .members
                .iter()
                .filter_map(|member| member.signature.as_ref())
                .chain(&class.constructor)
                .any(Signature::has_decorators);
        let decorators = self.options.decorators.unwrap_or_default();
        if !(accessors || has_decorators || decorators.assign_fields) {
            if let Some(properties) = &class.properties {
                let names = properties.names.iter();
                let fields: Vec<_> = names.map(|name| format!("{};", name.name)).collect();
                self.edits
                    .insert(class.open, format!(" {}", fields.join(" ")));
                self.set_properties(properties, &[], &[]);
            }
            let names = &class.private_names;
            let is_own = |found: &PrivateUse<'_>| names.iter().any(|name| name.0 == found.name);
            let others = private_uses.into_iter().filter(|found| !is_own(found));
            self.private_uses.extend(others);
            return Ok(());
        }
        let needs_name = class.name.is_none()
            && class
                .members
                .iter()
                .any(|member| member.kind == MemberKind::Accessor && member.is_static);
        let own: BTreeSet<&str> = class.private_names.iter().map(|(name, _)| *name).collect();
        let standard = has_decorators && !decorators.legacy;
        let names = if standard || needs_name {
            if let Some(at) = self.suspends.get(suspends) {
                return fail(
                    "a class with decorators cannot have an 'await' or 'yield' outside of its \
                     functions",
                    *at,
                );
            }
            self.names.standard = true;
            let prefix = class.prefix.take();
            let prefix = prefix.unwrap_or_else(|| self.names.next_class(self.source));
            Some(Names::new(prefix))
        } else {
            None
        };
        let mut writer = Writer {
            is_decorated: standard && !class.decorators.is_empty(),
            assigns: decorators.assign_fields,
            names,
            ..Writer::default()
        };
        writer.members(self, &class);
        if writer.is_decorated {
            self.map_private_uses(&writer, &class, &private_uses);
        }
        let others = private_uses
            .iter()
            .filter(|found| !own.contains(found.name));
        self.private_uses.extend(others.copied());
        if writer.names.is_some() {
            writer.wrap(self, &class);
        }
        writer.ends(self, &class);
        if let Some(properties) = &class.properties {
            self.set_properties(properties, &writer.before_properties, &writer.assignments);
        }
        if has_decorators && decorators.legacy {
            self.decorate_later(&class, &writer, &private_uses, decorators.metadata)?;
        }
        Ok(())
    }

    /// Lets uses of static private members find them also if decorators made another class.
    fn map_private_uses(&mut self, writer: &Writer, class: &Class<'a>, uses: &[PrivateUse<'a>]) {
        let Some(names) = &writer.names else {
            return;
        };
        for found in uses {
            if !class.private_names.contains(&(found.name, true)) {
                continue;
            }
            let (open, function, close) = match found.follows {
                Follows::In => ("", "only", ")"),
                Follows::New => ("(", "real", "))"),
                Follows::Other => ("", "real", ")"),
            };
            let state = &names.state;
            self.edits
                .insert(found.start, format!("{open}{state}.{function}("));
            self.edits.insert(found.end, close);
        }
    }

    /// Calls the decorators of `experimentalDecorators` after the class.
    fn decorate_later(
        &mut self,
        class: &Class<'a>,
        writer: &Writer,
        private_uses: &[PrivateUse<'a>],
        metadata: bool,
    ) -> Parsed<()> {
        self.names.legacy = true;
        let functions = format!("{}l", self.names.prefix(self.source));
        if class.role == ClassRole::Expression {
            let decorated = class.members.iter().find_map(|member| {
                let mut parameters = member.signature.iter().flat_map(|it| &it.parameters);
                let own = member.decorators.first();
                own.or_else(|| parameters.find_map(|parameter| parameter.decorators.first()))
            });
            let at = class.decorators.first().or(decorated);
            return fail(
                "a class that is no statement cannot have decorators of \"experimentalDecorators\"",
                at.map_or(class.start, |decorator| decorator.at),
            );
        }
        let class_name = class
            .name
            .map_or_else(|| name_of_default(self.source), |name| name.text.to_owned());
        let calls = LegacyCalls {
            functions: &functions,
            class: &class_name,
            type_parameters: class.parameters,
            metadata,
        };
        let mut parts = Vec::new();
        for is_static in [false, true] {
            for (index, member) in class.members.iter().enumerate() {
                if member.is_static != is_static || member.kind == MemberKind::StaticBlock {
                    continue;
                }
                let key = writer.keys.get(&index);
                calls.member(class, member, key, &mut parts);
            }
        }
        let constructor = class.constructor.as_ref();
        let decorates_class =
            !class.decorators.is_empty() || constructor.is_some_and(Signature::has_decorators);
        if let ClassRole::DefaultExport { start, end } = class.role {
            self.edits.blank(start, end, false);
        }
        let mut in_front = String::new();
        if decorates_class {
            let refers = self.references[class.references..]
                .iter()
                .any(|(name, at)| *name == class_name && (class.open..class.close).contains(at));
            if refers {
                // The names in it are of what decorators make of it.
                let _ = write!(in_front, "let {class_name}; {class_name} = ");
                if let Some(name) = class.name {
                    self.edits.replace(name.start, name.end(), "");
                }
                self.edits
                    .insert(class.open, format!(" static {{ {class_name} = this; }}"));
            } else {
                let _ = write!(in_front, "let {class_name} = ");
            }
        } else if class.name.is_none() {
            let _ = write!(in_front, "let {class_name} = ");
        }
        if !in_front.is_empty() {
            self.edits.insert(class.start, in_front);
        }
        let in_class = parts
            .iter()
            .filter_map(|part| match part {
                Part::Source(start, end) => Some(*start..*end),
                _ => None,
            })
            .any(|range| {
                private_uses
                    .iter()
                    .any(|found| range.contains(&found.start))
            });
        let mut after = Vec::new();
        if in_class {
            parts.insert(0, Part::Text("; static { ".to_owned()));
            parts.push(Part::Text("} ".to_owned()));
            self.put(class.close, parts);
        } else {
            after = parts;
        }
        after.insert(0, Part::Text("; ".to_owned()));
        if decorates_class {
            calls.class(class, constructor, &mut after);
        }
        if matches!(class.role, ClassRole::DefaultExport { .. }) {
            after.push(Part::Text(format!("export default {class_name};")));
        }
        for part in &after {
            if let Part::Type(source) = part {
                self.note_names_of_type(source);
            }
        }
        self.put(self.previous_end, after);
        self.cut_decorators(class);
        Ok(())
    }

    /// Leaves out the decorators where they are.
    fn cut_decorators(&mut self, class: &Class<'a>) {
        for decorator in &class.decorators {
            self.edits.cut(decorator.at, decorator.end);
        }
        for member in &class.members {
            if let Some(first) = member.decorators.first() {
                self.edits.insert(first.at, ";");
            }
            for decorator in &member.decorators {
                self.edits.cut(decorator.at, decorator.end);
            }
        }
        let methods = class.members.iter();
        let methods = methods.filter_map(|member| member.signature.as_ref());
        for signature in methods.chain(&class.constructor) {
            for parameter in &signature.parameters {
                for decorator in &parameter.decorators {
                    self.edits.cut(decorator.at, decorator.end);
                }
            }
        }
    }
}

/// What a class without a name is called as the default export.
fn name_of_default(source: &str) -> String {
    let mut name = "default_1".to_owned();
    while source.contains(&name) {
        name.push('_');
    }
    name
}

/// Writes the calls for the decorators of `experimentalDecorators`.
struct LegacyCalls<'b> {
    functions: &'b str,
    class: &'b str,
    type_parameters: Option<(usize, usize)>,
    metadata: bool,
}

impl LegacyCalls<'_> {
    /// The decorators of something and of its parameters.
    fn decorators(&self, own: &[Decorator], signature: Option<&Signature>, parts: &mut Vec<Part>) {
        for decorator in own {
            parts.push(Part::Source(decorator.start, decorator.end));
            parts.push(Part::Text(", ".to_owned()));
        }
        let parameters = signature.map_or(&[][..], |signature| &signature.parameters);
        for (index, parameter) in parameters.iter().enumerate() {
            for decorator in &parameter.decorators {
                let functions = self.functions;
                parts.push(Part::Text(format!("{functions}.parameter({index}, ")));
                parts.push(Part::Source(decorator.start, decorator.end));
                parts.push(Part::Text("), ".to_owned()));
            }
        }
    }

    fn metadata(&self, key: &str, value: Vec<Part>, parts: &mut Vec<Part>) {
        let functions = self.functions;
        parts.push(Part::Text(format!(
            "{functions}.metadata(\"design:{key}\", "
        )));
        parts.extend(value);
        parts.push(Part::Text("), ".to_owned()));
    }

    fn ty(&self, range: Option<(usize, usize)>, is_rest: bool, otherwise: &str) -> Part {
        range.map_or_else(
            || Part::Text(otherwise.to_owned()),
            |(start, end)| {
                Part::Type(TypeSource {
                    start,
                    end,
                    is_rest,
                    parameters: self.type_parameters,
                })
            },
        )
    }

    fn parameter_types(&self, signature: Option<&Signature>) -> Vec<Part> {
        let mut parts = vec![Part::Text("[".to_owned())];
        for parameter in signature.map_or(&[][..], |signature| &signature.parameters) {
            parts.push(self.ty(parameter.ty, parameter.is_rest, "Object"));
            parts.push(Part::Text(", ".to_owned()));
        }
        parts.push(Part::Text("]".to_owned()));
        parts
    }

    fn member(
        &self,
        class: &Class<'_>,
        member: &Member<'_>,
        key: Option<&String>,
        parts: &mut Vec<Part>,
    ) {
        let is_accessor = matches!(member.kind, MemberKind::Getter | MemberKind::Setter);
        let signature = if is_accessor {
            // Those of the setter's parameter only count with others, as for `tsc`.
            Self::other_accessor(class, member, MemberKind::Setter)
        } else {
            member.signature.as_ref()
        };
        let has_any = member.has_decorators()
            || !is_accessor && signature.is_some_and(Signature::has_decorators);
        if !has_any {
            return;
        }
        parts.push(Part::Text(format!("{}.apply([", self.functions)));
        self.decorators(&member.decorators, signature, parts);
        if self.metadata {
            let kind = member.kind;
            if member.is_field() {
                let ty = self.ty(member.ty, false, "Object");
                self.metadata("type", vec![ty], parts);
            } else if kind == MemberKind::Method {
                let function = Part::Text("Function".to_owned());
                self.metadata("type", vec![function], parts);
                self.metadata("paramtypes", self.parameter_types(signature), parts);
                let result = if member.is_async && !member.is_generator {
                    "Promise"
                } else {
                    "void 0"
                };
                let result = signature
                    .and_then(|signature| signature.result)
                    .map_or_else(
                        || Part::Text(result.to_owned()),
                        |range| self.ty(Some(range), false, ""),
                    );
                self.metadata("returntype", vec![result], parts);
            } else {
                self.accessor_types(class, member, parts);
            }
        }
        let name = member.name;
        let key = key.map_or_else(
            || match name.kind {
                Kind::Name => format!("\"{}\"", name.text),
                _ => name.text.to_owned(),
            },
            Clone::clone,
        );
        let place = if member.is_static { "" } else { ".prototype" };
        let value = if member.kind == MemberKind::Field {
            "void 0"
        } else {
            "null"
        };
        parts.push(Part::Text(format!(
            "], {}{place}, {key}, {value}); ",
            self.class
        )));
    }

    /// What is known of the getter or setter with the name of `member`.
    fn other_accessor<'c>(
        class: &'c Class<'_>,
        member: &Member<'_>,
        kind: MemberKind,
    ) -> Option<&'c Signature> {
        let mut members = class.members.iter();
        let found = members.find(|other| {
            other.kind == kind
                && other.is_static == member.is_static
                && other.name.text == member.name.text
                && !(member.is_computed() && other.start != member.start)
        });
        found.and_then(|other| other.signature.as_ref())
    }

    /// The type of a getter and its setter: that of the value the setter gets comes first.
    fn accessor_types(&self, class: &Class<'_>, member: &Member<'_>, parts: &mut Vec<Part>) {
        let setter = Self::other_accessor(class, member, MemberKind::Setter);
        let getter = Self::other_accessor(class, member, MemberKind::Getter);
        let value = setter.and_then(|setter| setter.parameters.first());
        let ty = value.and_then(|value| value.ty);
        let ty = ty.or_else(|| getter.and_then(|getter| getter.result));
        self.metadata("type", vec![self.ty(ty, false, "Object")], parts);
        let parameters = self.parameter_types(setter.or(getter));
        self.metadata("paramtypes", parameters, parts);
    }

    fn class(&self, class: &Class<'_>, constructor: Option<&Signature>, parts: &mut Vec<Part>) {
        let Self {
            functions,
            class: name,
            ..
        } = self;
        parts.push(Part::Text(format!("{name} = {functions}.apply([")));
        self.decorators(&class.decorators, constructor, parts);
        if self.metadata && constructor.is_some() {
            self.metadata("paramtypes", self.parameter_types(constructor), parts);
        }
        parts.push(Part::Text(format!("], {name}); ")));
    }
}

/// Changes the members of a class.
#[derive(Default)]
struct Writer {
    /// Decorators may make another class of it.
    is_decorated: bool,
    /// Fields are set, not defined.
    assigns: bool,
    /// There are names of its own, in a function around the class.
    names: Option<Names>,
    /// How many members have decorators.
    count: usize,
    /// What each of them is, for the functions that call them.
    static_rows: Vec<String>,
    rows: Vec<String>,
    static_field_rows: Vec<String>,
    field_rows: Vec<String>,
    /// What has to run before the next field, or at the end.
    pending: Pending,
    static_pending: Pending,
    /// How many static values are kept outside of the class.
    values: usize,
    /// Private names that are made.
    made: BTreeSet<String>,
    /// What the constructor has to do before it sets parameter properties.
    before_properties: Vec<String>,
    /// What it has to do after that.
    assignments: Vec<String>,
    /// Computed names that are kept, by member.
    keys: std::collections::BTreeMap<usize, String>,
    /// The key of members that are only there to have their names computed.
    slot: Option<String>,
}

impl Writer {
    fn members<'a>(&mut self, parser: &mut Parser<'a>, class: &Class<'a>) {
        let decorates = self.names.is_some();
        for member in &class.members {
            // Methods run what their decorators ask for before the first field.
            if decorates && member.has_decorators() && !member.is_field() {
                let (pending, list) = if member.is_static {
                    (&mut self.static_pending, "s")
                } else {
                    (&mut self.pending, "o")
                };
                pending.0 = vec![list.to_owned()];
            }
        }
        self.properties(parser, class);
        for (index, member) in class.members.iter().enumerate() {
            match member.kind {
                MemberKind::StaticBlock => {
                    let pending = self.take_pending(true);
                    if !pending.is_empty() {
                        let text = format!(" {}; ", pending.join("; "));
                        parser.edits.insert(member.name_end, text);
                    }
                }
                _ if member.is_field() => self.field(parser, class, index, member),
                _ if decorates && member.has_decorators() => self.method(parser, member),
                _ => self.name_for_later(parser, index, member),
            }
        }
    }

    /// Keeps the computed name of a method with decorators that are called after the class.
    fn name_for_later(&mut self, parser: &mut Parser<'_>, index: usize, member: &Member<'_>) {
        let signature = member.signature.as_ref();
        let has_any = member.has_decorators() || signature.is_some_and(Signature::has_decorators);
        if has_any && member.is_computed() {
            let name = parser.names.variable(parser.source);
            parser.edits.insert(member.name.end(), format!("{name} = "));
            self.keys.insert(index, name);
        }
    }

    /// The fields of parameter properties.
    fn properties(&mut self, parser: &mut Parser<'_>, class: &Class<'_>) {
        let Some(properties) = &class.properties else {
            return;
        };
        if self.assigns {
            self.before_properties = self.take_pending(false);
            return;
        }
        let mut text = String::new();
        for property in &properties.names {
            let pending = self.take_pending(false);
            let _ = write!(text, " {}", property.name);
            if !pending.is_empty() {
                let _ = write!(text, " = {}", pending.join(", "));
            }
            text.push(';');
        }
        parser.edits.insert(class.open, text);
    }

    /// Calls for all that has to run now.
    fn take_pending(&mut self, is_static: bool) -> Vec<String> {
        let pending = if is_static {
            std::mem::take(&mut self.static_pending)
        } else {
            std::mem::take(&mut self.pending)
        };
        let Some(names) = &self.names else {
            return Vec::new();
        };
        let target = self.target(is_static);
        let state = &names.state;
        let calls = pending.0.iter();
        calls
            .map(|list| format!("{state}.run({target}, {state}.{list})"))
            .collect()
    }

    /// What first values and functions of decorators are for.
    fn target(&self, is_static: bool) -> &str {
        match &self.names {
            Some(names) if is_static && self.is_decorated => &names.this,
            _ => "this",
        }
    }

    /// Puts the decorators of a member into a name in brackets. `head` comes before the bracket,
    /// `tail` after the decorators.
    fn decorators(
        &mut self,
        parser: &mut Parser<'_>,
        member: &Member<'_>,
        head: &str,
        tail: &str,
    ) -> usize {
        let index = self.count;
        self.count += 1;
        let Some(names) = &self.names else {
            return index;
        };
        for (at, decorator) in member.decorators.iter().enumerate() {
            let text = if at == 0 {
                format!(";{head}[({}.d[{index}] = [", names.state)
            } else {
                String::new()
            };
            parser.edits.replace(decorator.at, decorator.start, text);
            parser.bind_decorator(decorator, &names.receiver);
            let text = if at + 1 < member.decorators.len() {
                ", ".to_owned()
            } else {
                format!("], {tail}")
            };
            parser.edits.insert(decorator.end, text);
        }
        index
    }

    /// Makes the name of a member the end of what [`Self::decorators`] started.
    fn end_name(parser: &mut Parser<'_>, member: &Member<'_>, state: &str, index: usize) -> Key {
        let name = member.name;
        if member.is_computed() {
            let kept = format!("{state}.n[{index}]");
            parser
                .edits
                .replace(name.start, name.end(), format!("{kept} = {state}.key("));
            parser
                .edits
                .replace(member.name_end - 1, member.name_end, "))]");
            return Key::computed(kept);
        }
        let quote = if name.kind == Kind::Name { "\"" } else { "" };
        parser.edits.insert(name.start, quote);
        parser.edits.insert(member.name_end, format!("{quote})]"));
        Key::of(member)
    }

    fn row(&mut self, member: &Member<'_>, index: usize, key: &str, functions: &str) {
        let Some(names) = &self.names else {
            return;
        };
        let (kind, reads, writes) = match member.kind {
            MemberKind::Getter => ("getter", true, false),
            MemberKind::Setter => ("setter", false, true),
            MemberKind::Field => ("field", true, true),
            MemberKind::Accessor => ("accessor", true, true),
            _ => ("method", true, false),
        };
        let is_static = member.is_static;
        let mut access = "void 0".to_owned();
        if member.is_private() {
            let name = member.name.text;
            let object = if is_static && self.is_decorated {
                format!("{}.real(o)", names.state)
            } else {
                "o".to_owned()
            };
            access = format!("{{ has: (o) => {name} in {object}");
            if reads {
                let _ = write!(access, ", get: (o) => {object}.{name}");
            }
            if writes {
                let _ = write!(access, ", set: (o, v) => {{ {object}.{name} = v; }}");
            }
            access.push_str(" }");
        }
        let is_private = member.is_private();
        let row = format!(
            "[{index}, \"{kind}\", {key}, {is_static}, {is_private}, {access}, {functions}]"
        );
        let rows = match (member.kind == MemberKind::Field, is_static) {
            (true, true) => &mut self.static_field_rows,
            (true, false) => &mut self.field_rows,
            (false, true) => &mut self.static_rows,
            (false, false) => &mut self.rows,
        };
        rows.push(row);
    }

    fn method(&mut self, parser: &mut Parser<'_>, member: &Member<'_>) {
        let Some(names) = &self.names else {
            return;
        };
        let state = names.state.clone();
        let mut words = String::new();
        for (start, end) in &member.words {
            words.push_str(&parser.source[*start..*end]);
            words.push(' ');
            parser.edits.blank(*start, *end, false);
        }
        if !member.is_private() {
            let index = self.decorators(parser, member, &words, "");
            let key = Self::end_name(parser, member, &state, index);
            self.row(member, index, &key.value, "void 0");
            return;
        }
        let name = member.name.text;
        let word = member.static_word();
        let index = self.count;
        let kept = format!("{state}.p[{index}]");
        let caller = match member.kind {
            MemberKind::Getter => format!("get {name}() {{ return {kept}.get.call(this); }}"),
            MemberKind::Setter => format!("set {name}(v) {{ {kept}.set.call(this, v); }}"),
            _ => format!("get {name}() {{ return {kept}.value; }}"),
        };
        let head = format!("{word}{caller} {words}");
        let tail = format!("{state}.k[{index}] = Symbol())]");
        self.decorators(parser, member, &head, &tail);
        let (start, end) = (member.name.start, member.name.end());
        parser.edits.replace(start, end, "");
        self.row(member, index, &format!("\"{name}\""), "void 0");
    }

    /// A name for the value of a field with `accessor`.
    fn storage(&mut self, parser: &mut Parser<'_>, member: &Member<'_>) -> String {
        let text = member.name.text.trim_start_matches('#');
        let is_name = matches!(member.name.kind, Kind::Name | Kind::Private);
        let named = is_name.then(|| parser.names.storage(parser.source, text));
        // (Static and other members can have the same name, and `a` is not `#a`.)
        let named = named.flatten().filter(|name| !self.made.contains(name));
        let count = self.made.len();
        let name =
            named.unwrap_or_else(|| format!("#{}s{count}", parser.names.prefix(parser.source)));
        self.made.insert(name.clone());
        name
    }

    /// Changes the first value of a field, which starts at `at`, or gives it one there. `sign` is
    /// the `=` before it, `close` comes after it.
    fn value(
        &mut self,
        parser: &mut Parser<'_>,
        member: &Member<'_>,
        index: Option<usize>,
        sign: &str,
        close: &str,
    ) {
        let pending = self.take_pending(member.is_static);
        let mut before = String::new();
        let mut after = String::new();
        if !pending.is_empty() {
            let _ = write!(before, "({}, ", pending.join(", "));
            after.push(')');
        }
        if let (Some(index), Some(names)) = (index, &self.names) {
            let target = self.target(member.is_static);
            let _ = write!(before, "{}.first({target}, {index}, ", names.state);
            after.insert(0, ')');
            let next = if member.is_static {
                &mut self.static_pending
            } else {
                &mut self.pending
            };
            next.0.push(format!("x[{index}]"));
        }
        if let Some(equals) = member.equals {
            let sign = sign.trim();
            parser
                .edits
                .replace(equals, equals + 1, format!("{sign}{before}"));
            parser.edits.insert(member.end, after + close);
        } else if before.is_empty() {
            parser.edits.insert(member.name_end, close);
        } else {
            let text = format!("{sign}{before}void 0{after}{close}");
            parser.edits.insert(member.name_end, text);
        }
    }

    fn field<'a>(
        &mut self,
        parser: &mut Parser<'a>,
        class: &Class<'a>,
        position: usize,
        member: &Member<'a>,
    ) {
        if member.is_declared {
            // It only has decorators, for later.
            self.name_of_declared(parser, position, member);
            return;
        }
        let is_wrapped = self.names.is_some();
        let decorates = is_wrapped && member.has_decorators();
        let is_accessor = member.kind == MemberKind::Accessor;
        let assigns = self.assigns && !member.is_private() && !is_accessor;
        let in_constructor = self.assigns && !member.is_static && class.properties.is_some();
        let has_pending = is_wrapped
            && !if member.is_static {
                self.static_pending.0.is_empty()
            } else {
                self.pending.0.is_empty()
            };
        let changes = decorates || has_pending || is_accessor || assigns || in_constructor;
        if !changes {
            self.name_for_later(parser, position, member);
            return;
        }
        if is_accessor {
            self.accessor(parser, class, position, member, decorates, in_constructor);
            return;
        }
        let (index, key) = if decorates {
            let (index, key) = self.decorated_name(parser, member, assigns);
            (Some(index), key)
        } else if assigns && member.is_computed() {
            (None, self.name_in_slot(parser, position, member))
        } else {
            (None, Key::of(member))
        };
        if assigns {
            if !decorates {
                Self::blank_words(parser, member);
            }
            let has_value = member.equals.is_some() || index.is_some() || has_pending;
            if has_value {
                self.assigned(parser, member, index, &key, in_constructor);
            } else if !member.is_computed() {
                parser.edits.replace(member.name.start, member.name_end, "");
            }
        } else if in_constructor && (member.equals.is_some() || index.is_some() || has_pending) {
            let step = self.step(parser);
            let text = format!("; {step}() {{ this.{} ", member.name.text);
            parser.edits.insert(member.name_end, text);
            self.value(parser, member, index, "= ", "; };");
        } else {
            self.value(parser, member, index, " = ", ";");
        }
    }

    fn blank_words(parser: &mut Parser<'_>, member: &Member<'_>) {
        for (start, end) in &member.words {
            parser.edits.blank(*start, *end, false);
        }
    }

    /// Puts the decorators of a field into its name, or into that of a method if it is private or
    /// set by other code.
    fn decorated_name(
        &mut self,
        parser: &mut Parser<'_>,
        member: &Member<'_>,
        assigns: bool,
    ) -> (usize, Key) {
        let state = self.state();
        let index = self.count;
        let slot = format!("{state}.k[{index}] = Symbol())]() {{}} ");
        let word = member.static_word();
        Self::blank_words(parser, member);
        let mut key = Key::of(member);
        if member.is_private() {
            let tail = format!("{slot}{word}");
            self.decorators(parser, member, "static ", &tail);
        } else if assigns && member.is_computed() {
            self.decorators(parser, member, "static ", "");
            let kept = format!("{state}.n[{index}]");
            let (name, end) = (member.name, member.name_end);
            let head = format!("{kept} = {state}.key(");
            parser.edits.replace(name.start, name.end(), head);
            parser.edits.replace(end - 1, end, format!("), {slot}"));
            key = Key::computed(kept);
        } else if assigns {
            self.decorators(parser, member, "static ", &slot);
        } else {
            self.decorators(parser, member, word, "");
            key = Self::end_name(parser, member, &state, index);
        }
        self.row(member, index, &key.value, "void 0");
        (index, key)
    }

    /// Computes the name of a field when the class is made, in that of a method.
    fn name_in_slot(
        &mut self,
        parser: &mut Parser<'_>,
        position: usize,
        member: &Member<'_>,
    ) -> Key {
        let kept = parser.names.variable(parser.source);
        let slot = self.slot(parser);
        let (name, end) = (member.name, member.name_end);
        let head = format!("static [({kept} = ");
        parser.edits.replace(name.start, name.end(), head);
        let tail = format!(", {slot} ??= Symbol())]() {{}} ");
        parser.edits.replace(end - 1, end, tail);
        self.keys.insert(position, kept.clone());
        Key::computed(kept)
    }

    /// Sets a field instead of defining it.
    fn assigned(
        &mut self,
        parser: &mut Parser<'_>,
        member: &Member<'_>,
        index: Option<usize>,
        key: &Key,
        in_constructor: bool,
    ) {
        let target = self.target(member.is_static).to_owned();
        let (open, close) = if member.is_static {
            ("static { ".to_owned(), "; };")
        } else if in_constructor {
            (format!("{}() {{ ", self.step(parser)), "; };")
        } else {
            (format!("{} = void (", self.private(parser)), ");")
        };
        // The name stays where it is, unless it was computed before.
        if member.is_computed() {
            let access = &key.access;
            let text = format!("{open}{target}{access} ");
            parser.edits.insert(member.name_end, text);
        } else {
            let (before, after) = match member.name.kind {
                Kind::Name => (".", ""),
                _ => ("[", "]"),
            };
            let text = format!("{open}{target}{before}");
            parser.edits.insert(member.name.start, text);
            parser.edits.insert(member.name_end, after);
        }
        self.value(parser, member, index, " = ", close);
    }

    /// What the functions of the class are called on, if it has some.
    fn state(&self) -> String {
        let names = self.names.as_ref();
        names.map_or_else(String::new, |names| names.state.clone())
    }

    /// A private name that nothing else has.
    fn private(&mut self, parser: &mut Parser<'_>) -> String {
        let number = self.made.len();
        let name = format!("#{}f{number}", parser.names.prefix(parser.source));
        self.made.insert(name.clone());
        name
    }

    /// The name of a method that sets a field, which the constructor calls.
    fn step(&mut self, parser: &mut Parser<'_>) -> String {
        let name = self.private(parser);
        self.assignments.push(format!("this.{name}()"));
        name
    }

    fn slot(&mut self, parser: &mut Parser<'_>) -> String {
        self.slot
            .get_or_insert_with(|| parser.names.variable(parser.source))
            .clone()
    }

    /// Computes the name of a field that has no other code.
    fn name_of_declared(&mut self, parser: &Parser<'_>, position: usize, member: &Member<'_>) {
        if member.is_computed() {
            // The class has nothing to compute it in, so it is computed where it is needed.
            let (start, end) = (member.name.end(), member.name_end - 1);
            self.keys
                .insert(position, parser.source[start..end].to_owned());
        }
    }

    fn accessor<'a>(
        &mut self,
        parser: &mut Parser<'a>,
        class: &Class<'a>,
        position: usize,
        member: &Member<'a>,
        decorates: bool,
        in_constructor: bool,
    ) {
        let word = member.static_word();
        let storage = self.storage(parser, member);
        let state = self.state();
        // A static value is not in a private member if decorators can make another class.
        let is_outside = member.is_static && self.is_decorated;
        let outside = format!("{state}.v[{}]", self.values);
        self.values += usize::from(is_outside);
        let place = match (member.is_static, &self.names, class.name) {
            _ if is_outside => format!("{outside}.value"),
            (false, _, _) => format!("this.{storage}"),
            (true, Some(names), _) => format!("{}.{storage}", names.this),
            (true, None, name) => {
                format!("{}.{storage}", name.map_or("this", |name| name.text))
            }
        };
        let name = member.name;
        let argument = format!("{}a", parser.names.prefix(parser.source));
        let mut index = None;
        let mut text;
        if decorates && member.is_private() {
            let number = self.count;
            Self::blank_words(parser, member);
            let kept = format!("{state}.p[{number}]");
            let tail = format!("{state}.k[{number}] = Symbol())]() {{}} {word}get ");
            self.decorators(parser, member, "static ", &tail);
            text = format!(
                "() {{ return {kept}.get.call(this); }} {word}set {}(v) {{ \
                 {kept}.set.call(this, v); }} ",
                name.text
            );
            let functions = format!(
                "{{ get: function () {{ return {place}; }}, set: function (value) {{ {place} = \
                 value; }} }}"
            );
            self.row(member, number, &format!("\"{}\"", name.text), &functions);
            index = Some(number);
        } else {
            let access = if decorates {
                Self::blank_words(parser, member);
                let number = self.decorators(parser, member, &format!("{word}get "), "");
                index = Some(number);
                let key = Self::end_name(parser, member, &state, number);
                self.row(member, number, &key.value, "void 0");
                if member.is_computed() {
                    key.access
                } else {
                    name.text.to_owned()
                }
            } else {
                if let Some((start, end)) = member.words.last() {
                    parser.edits.replace(*start, *end, "get");
                }
                if member.is_computed() {
                    let kept = parser.names.variable(parser.source);
                    parser.edits.insert(name.end(), format!("{kept} = "));
                    let access = format!("[{kept}]");
                    self.keys.insert(position, kept);
                    access
                } else {
                    name.text.to_owned()
                }
            };
            text = format!(
                "() {{ return {place}; }} {word}set {access}({argument}) {{ {place} = {argument}; \
                 }} "
            );
        }
        let has_value = member.equals.is_some() || index.is_some();
        if is_outside {
            let _ = write!(text, "static {{ {outside} = {{ value");
            parser.edits.insert(member.name_end, text);
            let pending = !self.static_pending.0.is_empty();
            let end = if member.equals.is_none() && index.is_none() && !pending {
                ": void 0 }; };"
            } else {
                " }; };"
            };
            self.value(parser, member, index, ": ", end);
        } else if in_constructor && has_value {
            let step = self.step(parser);
            let _ = write!(text, "{storage}; {step}() {{ this.{storage} ");
            parser.edits.insert(member.name_end, text);
            self.value(parser, member, index, "= ", "; };");
        } else {
            let _ = write!(text, "{word}{storage}");
            parser.edits.insert(member.name_end, text);
            self.value(parser, member, index, " = ", ";");
        }
    }

    /// Puts a function around the class that has the names it needs.
    fn wrap(&self, parser: &mut Parser<'_>, class: &Class<'_>) {
        let Some(names) = &self.names else {
            return;
        };
        let Names {
            state,
            this,
            receiver,
            ..
        } = names;
        let functions = format!("{}s", parser.names.prefix(parser.source));
        let own_name = class.name.map(|name| name.text);
        let declares = match class.role {
            ClassRole::Expression => None,
            _ => own_name,
        };
        let first = class.decorators.first().map(|decorator| decorator.at);
        let mut head = String::new();
        if let (ClassRole::Declaration { start: Some(start) }, Some(first)) = (class.role, first)
            && start > first
            && parser.scope_kind() != ScopeKind::Namespace
        {
            // The `export` is between the decorators and the class.
            head.push_str("export ");
            parser.edits.blank(start, start + "export".len(), false);
        }
        if let Some(name) = declares {
            let _ = write!(head, "let {name} = ");
        }
        if class.role == ClassRole::Expression {
            // It may come after a `new`.
            head.push('(');
        }
        let _ = write!(
            head,
            "(() => {{ let {this}, {receiver}, {state} = {functions}({}",
            self.count
        );
        if let (ClassRole::DefaultExport { start, end }, Some(_)) = (class.role, own_name) {
            parser.edits.blank(start, end, false);
        }
        let keyword = (class.start, class.start + "class".len());
        if class.decorators.is_empty() {
            head.push_str("); return ");
            parser.edits.insert(class.start, head);
        } else {
            head.push_str(", [");
            for (at, decorator) in class.decorators.iter().enumerate() {
                let is_last = at + 1 == class.decorators.len();
                parser
                    .edits
                    .replace(decorator.at, decorator.start, std::mem::take(&mut head));
                parser.bind_decorator(decorator, receiver);
                parser
                    .edits
                    .insert(decorator.end, if is_last { "]);" } else { ", " });
            }
            let start = own_name.map_or_else(
                || "0, class".to_owned(),
                |name| format!("var {name} = class"),
            );
            parser.edits.replace(keyword.0, keyword.1, start);
            if let Some(name) = class.name {
                parser.edits.replace(name.start, name.end(), "");
            }
        }
        let mut tail = String::new();
        if !class.decorators.is_empty() {
            let name = own_name.map_or_else(String::new, |name| format!("{name} = "));
            let _ = write!(tail, "; return {name}{this}");
        }
        tail.push_str("; })()");
        match (class.role, own_name) {
            (ClassRole::Expression, _) => tail.push(')'),
            (ClassRole::DefaultExport { .. }, Some(name)) => {
                let _ = write!(tail, "; export default {name};");
            }
            _ => tail.push(';'),
        }
        parser.edits.insert(parser.previous_end, tail);
    }

    /// The blocks at the start and the end of the class.
    fn ends(&mut self, parser: &mut Parser<'_>, class: &Class<'_>) {
        if let Some(slot) = &self.slot {
            parser
                .edits
                .insert(class.open, format!(" static {{ delete this[{slot}]; }}"));
        }
        let pending = self.take_pending(false);
        let mut static_pending = self.take_pending(true);
        let Some(names) = &self.names else {
            return;
        };
        let Names {
            state,
            this,
            prefix,
            ..
        } = names;
        let rows = [
            &self.static_rows,
            &self.rows,
            &self.static_field_rows,
            &self.field_rows,
        ];
        let rows: Vec<&str> = rows.into_iter().flatten().map(String::as_str).collect();
        let name = match (&class.name, &class.given_name) {
            (None, Some(name)) => name.as_str(),
            _ => "void 0",
        };
        let own = class.name.filter(|_| self.is_decorated);
        let own = own.map_or_else(String::new, |name| format!("{} = ", name.text));
        parser.edits.insert(
            class.open,
            format!(
                " static {{ {own}{this} = {state}.apply(this, {}, {name}, [{}]); }}",
                class.derived,
                rows.join(", ")
            ),
        );
        if self.is_decorated {
            static_pending.push(format!("{state}.run({this}, {state}.c)"));
        }
        let mut text = String::new();
        if self.assigns && class.properties.is_some() {
            self.assignments.extend(pending);
        } else if !pending.is_empty() {
            let _ = write!(text, "; #{prefix}z = ({});", pending.join(", "));
        }
        if !static_pending.is_empty() {
            let _ = write!(text, "; static {{ {}; }}", static_pending.join("; "));
        }
        parser.edits.insert(class.close, text);
    }
}
