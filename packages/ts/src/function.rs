//! Functions, their parameters, and patterns.

use crate::decorators::Decorator;
use crate::lexer::{Kind, Token};
use crate::parser::{Parsed, Parser, ScopeKind, fail};

/// A constructor's `private a`, which is also a field.
#[derive(Debug, Clone, Copy)]
pub struct ParameterProperty<'a> {
    pub name: &'a str,
}

/// The body of a function.
#[derive(Debug, Clone, Copy)]
pub struct Body {
    /// Where its first statement after directives can be.
    pub start: usize,
}

/// What the metadata of decorators says about a method.
#[derive(Debug, Default)]
pub struct Signature {
    pub parameters: Vec<Parameter>,
    /// Where the type of its result is, with the colon.
    pub result: Option<(usize, usize)>,
}

impl Signature {
    /// Whether any of the parameters has decorators.
    pub fn has_decorators(&self) -> bool {
        let mut parameters = self.parameters.iter();
        parameters.any(|parameter| !parameter.decorators.is_empty())
    }
}

#[derive(Debug)]
pub struct Parameter {
    pub decorators: Vec<Decorator>,
    pub is_rest: bool,
    /// Where its type is, with the colon.
    pub ty: Option<(usize, usize)>,
}

pub fn is_modifier(word: &str) -> bool {
    matches!(
        word,
        "public" | "private" | "protected" | "readonly" | "override"
    )
}

impl<'a> Parser<'a> {
    /// A function expression from `async` or `function`.
    pub fn function_expression(&mut self) -> Parsed<()> {
        let is_async = self.eat_word("async")?;
        self.eat_word("function")?;
        let is_generator = self.eat("*")?;
        if self.token.is_identifier() {
            self.bump()?;
        }
        if self.function(is_async, is_generator)?.is_none() {
            return self.expected("'{'");
        }
        Ok(())
    }

    /// Type parameters, parameters, result and body, if it has one.
    pub fn function(&mut self, is_async: bool, is_generator: bool) -> Parsed<Option<Body>> {
        self.function_with(is_async, is_generator, None)
    }

    pub fn function_with(
        &mut self,
        is_async: bool,
        is_generator: bool,
        properties: Option<&mut Vec<ParameterProperty<'a>>>,
    ) -> Parsed<Option<Body>> {
        let mut signature = self.signature.take();
        let method_this = self.method_this.take();
        let this_name = std::mem::replace(&mut self.this_name, method_this);
        let suspends = self.suspends.len();
        let before = self.context;
        self.context.is_async = is_async;
        self.context.is_generator = is_generator;
        self.context.no_in = false;
        self.context.colon_ends = false;
        self.erase_type_parameters()?;
        let bound = self.bound.len();
        self.parameters(properties, signature.as_mut())?;
        self.bound.truncate(bound);
        if self.at(":") {
            let start = self.token.start;
            self.bump()?;
            self.return_type()?;
            self.erase(start);
            if let Some(signature) = &mut signature {
                signature.result = Some((start, self.previous_end));
            }
        }
        let body = if self.at("{") {
            Some(self.function_body()?)
        } else {
            None
        };
        self.context = before;
        self.this_name = this_name;
        self.suspends.truncate(suspends);
        self.signature = signature;
        Ok(body)
    }

    fn parameters(
        &mut self,
        mut properties: Option<&mut Vec<ParameterProperty<'a>>>,
        mut signature: Option<&mut Signature>,
    ) -> Parsed<()> {
        self.expect("(")?;
        while !self.at(")") {
            let decorators = self.decorators()?;
            if let Some(decorator) = decorators.first() {
                if !self.has_legacy_decorators() {
                    return fail(
                        "parameters can only have the decorators of \"experimentalDecorators\"",
                        decorator.at,
                    );
                }
                if signature.is_none() {
                    return fail(
                        "only the parameters of a method can have decorators",
                        decorator.at,
                    );
                }
            }
            let start = self.token.start;
            if self.eat_word("this")? {
                self.annotation(None)?;
                self.eat(",")?;
                self.erase(start);
                continue;
            }
            while is_modifier(self.token.text) && self.is_before_parameter() {
                self.bump()?;
            }
            if self.token.start > start {
                self.erase(start);
                let Some(properties) = properties.as_deref_mut() else {
                    return fail(
                        "only the parameters of a constructor can be properties",
                        start,
                    );
                };
                if !self.token.is_identifier() {
                    return self.expected("the name of a property");
                }
                properties.push(ParameterProperty {
                    name: self.token.text,
                });
            }
            let is_rest = self.eat("...")?;
            let name = self.token;
            self.binding()?;
            let mark = self.token.start;
            if self.eat("?")? && !self.at(":") {
                self.erase(mark);
            }
            let typed = self.annotation(Some(mark))?;
            if let Some(signature) = &mut signature {
                signature.parameters.push(Parameter {
                    decorators,
                    is_rest,
                    ty: typed.then_some((mark, self.previous_end)),
                });
            }
            if self.eat("=")? {
                self.names_class(name);
                self.assignment()?;
            }
            if !self.eat(",")? {
                break;
            }
        }
        self.expect(")")
    }

    /// Whether the word that is next is a modifier, not the parameter's name.
    fn is_before_parameter(&self) -> bool {
        let next = self.peek();
        next.kind == Kind::Name || matches!(next.text, "{" | "[" | "...")
    }

    /// `{ … }` of a function.
    pub fn function_body(&mut self) -> Parsed<Body> {
        self.expect("{")?;
        let mut start = self.previous_end;
        let before = self.context;
        self.context.no_in = false;
        self.context.colon_ends = false;
        self.push_scope(ScopeKind::Block);
        let mut in_directives = true;
        while !self.at("}") {
            in_directives &= self.token.kind == Kind::String;
            self.statement()?;
            if in_directives {
                start = self.previous_end;
            }
        }
        self.pop_scope();
        self.context = before;
        self.expect("}")?;
        Ok(Body { start })
    }

    /// A name or pattern that is bound.
    pub fn binding(&mut self) -> Parsed<()> {
        self.check_depth()?;
        if self.eat("[")? {
            while !self.at("]") {
                if self.eat(",")? {
                    continue;
                }
                self.eat("...")?;
                self.binding_with_default()?;
                if !self.at("]") && !self.at(",") {
                    return self.expected("']'");
                }
            }
            return self.expect("]");
        }
        if self.eat("{")? {
            while !self.at("}") {
                self.bound_property()?;
                if !self.eat(",")? {
                    break;
                }
            }
            return self.expect("}");
        }
        let name = self.identifier()?;
        self.bound.push(name.text);
        Ok(())
    }

    fn bound_property(&mut self) -> Parsed<()> {
        if self.eat("...")? {
            return self.binding();
        }
        let name: Token<'a> = self.token;
        self.property_name()?;
        if self.eat(":")? {
            return self.binding_with_default();
        }
        if !name.is_identifier() {
            return self.expected("':'");
        }
        self.bound.push(name.text);
        self.default_value(name)
    }

    fn binding_with_default(&mut self) -> Parsed<()> {
        let name = self.token;
        self.binding()?;
        self.default_value(name)
    }

    fn default_value(&mut self, name: Token<'a>) -> Parsed<()> {
        if self.eat("=")? {
            self.names_class(name);
            self.inside(Self::assignment)?;
        }
        Ok(())
    }
}
