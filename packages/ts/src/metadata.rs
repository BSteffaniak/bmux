//! What `emitDecoratorMetadata` says about types: the functions that stand for them at run time.
//!
//! One file does not say what the names it imports are. As `tsc` does with one file, they are what
//! they turn out to be when the code runs: a function, or else `Object`.

use std::collections::BTreeSet;

use crate::constant::Value;
use crate::edit::TypeSource;
use crate::lexer::Kind;
use crate::parser::{Parsed, Parser};

/// How many aliases one type may lead through.
const MAX_ALIASES: usize = 1000;

/// A name that the source gives a type.
#[derive(Debug, Clone)]
pub enum NamedType<'a> {
    /// An interface.
    Object,
    /// Where `A<T> = B` is.
    Alias(usize, usize),
    /// Its members, and whether they are strings.
    Enum(Vec<(&'a str, bool)>),
}

/// What stands for a type.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stands {
    /// Code for it.
    For(String),
    Any,
    Never,
    Unknown,
    /// `null` or `undefined`.
    Nothing,
}

impl Stands {
    fn new(name: &str) -> Self {
        Self::For(name.to_owned())
    }

    fn code(self) -> String {
        match self {
            Self::For(code) => code,
            Self::Any | Self::Unknown => "Object".to_owned(),
            Self::Never | Self::Nothing => "void 0".to_owned(),
        }
    }
}

/// Reads types a second time.
struct Reader<'a, 'b> {
    parser: Parser<'a>,
    types: &'b dyn Fn(&str) -> Option<NamedType<'a>>,
    /// The type parameters of the class, as code.
    parameters: Vec<(&'a str, Option<Stands>)>,
    functions: &'b str,
    /// The names of classes in the source.
    classes: &'b BTreeSet<&'a str>,
    strict: bool,
    aliases: usize,
    names: BTreeSet<&'a str>,
}

impl Reader<'_, '_> {
    fn go_to(&mut self, start: usize) -> Parsed<()> {
        self.parser.lexer.at = start;
        self.parser.token = self.parser.lexer.next()?;
        self.parser.previous_end = start;
        Ok(())
    }

    fn read_parameters(&mut self, start: usize) -> Parsed<()> {
        self.go_to(start)?;
        self.parser.expect("<")?;
        while !self.parser.at(">") {
            while matches!(self.parser.token.text, "const" | "in" | "out")
                && self.parser.peek().kind == Kind::Name
                && !self.parser.peek().is_word("extends")
            {
                self.parser.bump()?;
            }
            let name = self.parser.identifier()?.text;
            let bound = if self.parser.eat_word("extends")? {
                Some(self.ty()?)
            } else {
                None
            };
            self.parameters.push((name, bound));
            if self.parser.eat("=")? {
                self.parser.ty()?;
            }
            if !self.parser.eat(",")? {
                break;
            }
        }
        Ok(())
    }

    /// `?: T`, also of a result: `: a is T`.
    fn annotation(&mut self, source: &TypeSource) -> Parsed<Stands> {
        self.go_to(source.start)?;
        while self.parser.at("?") || self.parser.at("!") {
            self.parser.bump()?;
        }
        self.parser.expect(":")?;
        if source.is_rest {
            return self.element(source.end);
        }
        let next = self.parser.peek();
        if self.parser.token.kind == Kind::Name && next.kind == Kind::Name && !next.on_new_line {
            if next.text == "is" {
                return Ok(Stands::new("Boolean"));
            }
            if self.parser.at_word("asserts") {
                return Ok(Stands::Nothing);
            }
        }
        self.ty()
    }

    /// The type of the elements of `T[]` or `Array<T>`, which ends at `end`.
    fn element(&mut self, end: usize) -> Parsed<Stands> {
        let start = self.parser.token.start;
        if matches!(self.parser.token.text, "Array" | "ReadonlyArray") {
            let name = self.parser.bump()?;
            if self.parser.at("<") {
                self.parser.bump()?;
                let element = self.ty()?;
                self.parser.expect(">")?;
                return Ok(
                    if self.parser.previous_end == end && name.kind == Kind::Name {
                        element
                    } else {
                        Stands::Any
                    },
                );
            }
            self.go_to(start)?;
        }
        let element = self.simple()?;
        let mut last = element;
        while self.parser.at("[") {
            self.parser.bump()?;
            if !self.parser.eat("]")? {
                return Ok(Stands::Any);
            }
            if self.parser.previous_end == end {
                return Ok(last);
            }
            last = Stands::new("Array");
        }
        Ok(Stands::Any)
    }

    fn ty(&mut self) -> Parsed<Stands> {
        self.parser.check_depth()?;
        let mut results = Vec::new();
        loop {
            let found = self.union()?;
            let is_condition = self.parser.at_word("extends")
                && !self.parser.token.on_new_line
                && !self.parser.context.no_condition;
            if !is_condition {
                results.push(found);
                break;
            }
            self.parser.bump()?;
            self.parser.bounded_type()?;
            self.parser.expect("?")?;
            results.push(self.ty()?);
            self.parser.expect(":")?;
        }
        Ok(if results.len() == 1 {
            results.remove(0)
        } else {
            self.together(results, false)
        })
    }

    fn union(&mut self) -> Parsed<Stands> {
        self.parser.eat("|")?;
        let mut all = Vec::new();
        loop {
            self.parser.eat("&")?;
            let mut parts = Vec::new();
            loop {
                parts.push(self.operand()?);
                if !self.parser.eat("&")? {
                    break;
                }
            }
            all.push(if parts.len() == 1 {
                parts.remove(0)
            } else {
                self.together(parts, true)
            });
            if !self.parser.eat("|")? {
                break;
            }
        }
        Ok(if all.len() == 1 {
            all.remove(0)
        } else {
            self.together(all, false)
        })
    }

    /// What stands for all of `types`, if one does.
    fn together(&self, types: Vec<Stands>, all_apply: bool) -> Stands {
        let mut same: Option<Stands> = None;
        for found in types {
            match found {
                Stands::Never if all_apply => return Stands::Never,
                Stands::Unknown if !all_apply => return Stands::Any,
                Stands::Any => return Stands::Any,
                Stands::Never | Stands::Unknown => continue,
                Stands::Nothing if !self.strict => continue,
                _ => {}
            }
            match &same {
                Some(other) if *other != found => return Stands::Any,
                _ => same = Some(found),
            }
        }
        same.unwrap_or(Stands::Nothing)
    }

    fn operand(&mut self) -> Parsed<Stands> {
        if self.parser.at_function_type() {
            self.parser.function_type()?;
            return Ok(Stands::new("Function"));
        }
        if self.parser.at_word("readonly") && self.parser.is_type_operator() {
            self.parser.bump()?;
            return self.operand();
        }
        if matches!(self.parser.token.text, "keyof" | "unique" | "infer")
            && self.parser.is_type_operator()
        {
            self.parser.operand()?;
            return Ok(Stands::Any);
        }
        let mut found = self.simple()?;
        while self.parser.at("[") && !self.parser.token.on_new_line {
            self.parser.bump()?;
            if self.parser.at("]") {
                found = Stands::new("Array");
            } else {
                self.parser.inside(Parser::ty)?;
                found = Stands::Any;
            }
            self.parser.expect("]")?;
        }
        Ok(found)
    }

    fn simple(&mut self) -> Parsed<Stands> {
        let token = self.parser.token;
        if self.parser.at("(") {
            self.parser.bump()?;
            let bounded = std::mem::take(&mut self.parser.context.no_condition);
            let found = self.ty()?;
            self.parser.context.no_condition = bounded;
            self.parser.expect(")")?;
            return Ok(found);
        }
        if token.kind != Kind::Name {
            self.parser.simple_type()?;
            return Ok(match token.kind {
                Kind::Number if token.text.ends_with('n') => Stands::new("BigInt"),
                Kind::Number => Stands::new("Number"),
                Kind::String | Kind::Template => Stands::new("String"),
                _ if token.is("[") => Stands::new("Array"),
                _ if token.is("-") => Stands::new("Number"),
                _ => Stands::Any,
            });
        }
        let is_name = !self.parser.peek().is(".");
        let keyword = match token.text {
            "unknown" => Some(Stands::Unknown),
            "never" => Some(Stands::Never),
            "null" | "undefined" => Some(Stands::Nothing),
            "void" => Some(Stands::new("void 0")),
            "boolean" | "true" | "false" => Some(Stands::new("Boolean")),
            "string" => Some(Stands::new("String")),
            "number" => Some(Stands::new("Number")),
            "bigint" => Some(Stands::new("BigInt")),
            "symbol" => Some(Stands::new("Symbol")),
            "any" | "object" | "this" => Some(Stands::Any),
            _ => None,
        };
        if let Some(found) = keyword.filter(|_| is_name) {
            self.parser.bump()?;
            return Ok(found);
        }
        if matches!(token.text, "typeof" | "import") {
            self.parser.simple_type()?;
            return Ok(Stands::Any);
        }
        self.reference()
    }

    /// `A.B<T>`
    fn reference(&mut self) -> Parsed<Stands> {
        let first = self.parser.identifier()?.text;
        let mut path = vec![first];
        while self.parser.eat(".")? {
            path.push(self.parser.bump()?.text);
        }
        if self.parser.at_open_angle() && !self.parser.token.on_new_line {
            self.parser.type_arguments()?;
        }
        let parameter = self
            .parameters
            .iter()
            .rev()
            .find(|(name, _)| *name == first);
        if let Some((_, bound)) = parameter {
            return Ok(bound.clone().unwrap_or(Stands::Any));
        }
        match (self.types)(first) {
            Some(NamedType::Object) if path.len() == 1 => return Ok(Stands::Any),
            Some(NamedType::Alias(start, end)) if path.len() == 1 => {
                return self.alias(start, end);
            }
            Some(NamedType::Enum(members)) => {
                let wanted = path.get(1);
                let mut members = members
                    .iter()
                    .filter(|(name, _)| wanted.is_none_or(|wanted| wanted == name))
                    .map(|(_, is_string)| *is_string);
                let is_string = members.next().unwrap_or(false);
                return Ok(if members.all(|other| other == is_string) {
                    Stands::new(if is_string { "String" } else { "Number" })
                } else {
                    Stands::Any
                });
            }
            _ => {}
        }
        self.names.insert(first);
        let functions = self.functions;
        let path = path.join("?.");
        let code = format!("{functions}.type(typeof {first} !== \"undefined\" && {path})");
        Ok(Stands::For(code))
    }

    /// What the type `A = B` stands for. If `B` is a class, it is not that but its objects.
    fn alias(&mut self, start: usize, end: usize) -> Parsed<Stands> {
        self.aliases += 1;
        if self.aliases > MAX_ALIASES {
            return Ok(Stands::Any);
        }
        let (lexer, token, previous_end, context) = (
            self.parser.lexer,
            self.parser.token,
            self.parser.previous_end,
            self.parser.context,
        );
        let parameters = std::mem::take(&mut self.parameters);
        self.go_to(start)?;
        self.parser.bump()?;
        if self.parser.at("<") {
            self.read_parameters(self.parser.token.start)?;
            for (_, bound) in &mut self.parameters {
                *bound = None;
            }
            self.parser.expect(">")?;
        }
        self.parser.context = crate::parser::Context::default();
        self.parser.expect("=")?;
        let is_class = self.parser.token.is_identifier() && {
            let (types, name) = (self.types, self.parser.token.text);
            types(name).is_none() && self.is_own_class(name)
        };
        let found = self.ty()?;
        let _ = end;
        self.parameters = parameters;
        self.parser.lexer = lexer;
        self.parser.token = token;
        self.parser.previous_end = previous_end;
        self.parser.context = context;
        Ok(if is_class { Stands::Any } else { found })
    }

    fn is_own_class(&self, name: &str) -> bool {
        self.classes.contains(name)
    }
}

impl<'a> Parser<'a> {
    /// Remembers a type for the metadata, if that is asked for.
    pub fn note_type(&mut self, name: &'a str, ty: NamedType<'a>) {
        let options = self.options.decorators.as_ref();
        if options.is_some_and(|options| options.metadata) {
            self.named_types.insert(name, ty);
        }
    }

    /// Remembers the enum that was just read.
    pub fn note_enum(&mut self, name: &'a str) {
        let Some(known) = self.enums.last() else {
            return;
        };
        let members = known.members.iter();
        let members = members.map(|(name, value)| (*name, matches!(value, Some(Value::Text))));
        let members = members.collect();
        self.note_type(name, NamedType::Enum(members));
    }

    /// Counts the names a type uses as values, before all of the source is known.
    pub fn note_names_of_type(&mut self, source: &TypeSource) {
        let (_, names) = self.value_of_type(source, "", &|_| None);
        for name in names {
            self.references.push((name, usize::MAX));
        }
    }

    /// Puts in what stands for types, now that all names are known.
    pub fn resolve_types(&mut self) {
        if !self.names.legacy {
            return;
        }
        let functions = format!("{}l", self.names.prefix(self.source));
        let mut edits = std::mem::take(&mut self.edits);
        edits.resolve_types(|source| {
            let types = |name: &str| {
                let is_type = self.modules.is_type(name);
                let known = self.named_types.get(name).cloned();
                match known {
                    Some(NamedType::Object) | None => is_type.then_some(NamedType::Object),
                    known => known,
                }
            };
            self.value_of_type(source, &functions, &types).0
        });
        self.edits = edits;
    }

    fn value_of_type(
        &self,
        source: &TypeSource,
        functions: &str,
        types: &dyn Fn(&str) -> Option<NamedType<'a>>,
    ) -> (String, BTreeSet<&'a str>) {
        let parser = Parser::new(self.source, self.options);
        let mut reader = Reader {
            parser,
            types,
            parameters: Vec::new(),
            functions,
            classes: &self.own_classes,
            strict: self
                .options
                .decorators
                .is_some_and(|options| options.strict_null_checks),
            aliases: 0,
            names: BTreeSet::new(),
        };
        let mut read = || {
            if let Some((start, _)) = source.parameters {
                reader.read_parameters(start)?;
                reader.names.clear();
            }
            reader.annotation(source)
        };
        // It was read before, so this cannot fail but for its depth.
        let found: Parsed<Stands> = read();
        (
            found.map_or_else(|_| "Object".to_owned(), Stands::code),
            reader.names,
        )
    }
}
