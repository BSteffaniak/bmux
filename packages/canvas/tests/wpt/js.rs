//! A small JavaScript subset interpreter for the WPT canvas test bodies: literals, `var` /
//! `let` / `const`, assignment operators, arithmetic and comparison, member and index
//! access, calls, `new`, array and object literals, `for` / `for...of` / `if` / blocks,
//! function declarations, and the WPT `@assert` / `@nonfinite` directives (as statements).
//! Host objects (the canvas API) live in `host.rs`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::host::{self, HostObj};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Num(f64),
    Str(String),
    Ident(String),
    Punct(&'static str),
    Directive(String),
}

const PUNCTS: [&str; 44] = [
    "===", "!==", "**=", "...", "<<=", ">>=", "==", "!=", "<=", ">=", "&&", "||", "++", "--", "+=",
    "-=", "*=", "/=", "%=", "=>", "**", "??", "?.", "<<", ">>", "+", "-", "*", "/", "%", "=", "<",
    ">", "!", "(", ")", "[", "]", "{", "}", ",", ";", ".", ":",
];

pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '@' {
            let start = i;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            let text: String = chars[start + 1..i].iter().collect();
            out.push(Token::Directive(
                text.trim().trim_end_matches(';').trim().to_owned(),
            ));
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit)) {
            let start = i;
            if c == '0' && matches!(chars.get(i + 1), Some('x' | 'X')) {
                i += 2;
                while i < chars.len() && chars[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let text: String = chars[start + 2..i].iter().collect();
                out.push(Token::Num(
                    i64::from_str_radix(&text, 16).map_err(|e| e.to_string())? as f64,
                ));
                continue;
            }
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            if i < chars.len() && matches!(chars[i], 'e' | 'E') {
                i += 1;
                if i < chars.len() && matches!(chars[i], '+' | '-') {
                    i += 1;
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let text: String = chars[start..i].iter().collect();
            out.push(Token::Num(
                text.parse().map_err(|_| format!("bad number {text}"))?,
            ));
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            let quote = c;
            i += 1;
            let mut s = String::new();
            while i < chars.len() && chars[i] != quote {
                if chars[i] == '\\' {
                    i += 1;
                    match chars.get(i) {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some('r') => s.push('\r'),
                        Some('f') => s.push('\u{c}'),
                        Some('v') => s.push('\u{b}'),
                        Some('0') => s.push('\0'),
                        Some('u') => {
                            let hex: String = chars[i + 1..i + 5].iter().collect();
                            s.push(
                                char::from_u32(
                                    u32::from_str_radix(&hex, 16).map_err(|e| e.to_string())?,
                                )
                                .unwrap_or('?'),
                            );
                            i += 4;
                        }
                        Some('x') => {
                            let hex: String = chars[i + 1..i + 3].iter().collect();
                            s.push(
                                char::from_u32(
                                    u32::from_str_radix(&hex, 16).map_err(|e| e.to_string())?,
                                )
                                .unwrap_or('?'),
                            );
                            i += 2;
                        }
                        Some(&other) => s.push(other),
                        None => {}
                    }
                } else {
                    if quote == '`' && chars[i] == '$' && chars.get(i + 1) == Some(&'{') {
                        return Err("template literal substitution".into());
                    }
                    s.push(chars[i]);
                }
                i += 1;
            }
            i += 1;
            out.push(Token::Str(s));
            continue;
        }
        if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            out.push(Token::Ident(chars[start..i].iter().collect()));
            continue;
        }
        let rest: String = chars[i..chars.len().min(i + 3)].iter().collect();
        let Some(p) = PUNCTS.iter().find(|p| rest.starts_with(**p)) else {
            return Err(format!("unexpected character {c:?}"));
        };
        out.push(Token::Punct(p));
        i += p.chars().count();
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64),
    Str(String),
    Ident(String),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    New(Box<Expr>, Vec<Expr>),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Logical(&'static str, Box<Expr>, Box<Expr>),
    Assign(&'static str, Box<Expr>, Box<Expr>),
    Update(&'static str, bool, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Function(Rc<Function>),
}

#[derive(Debug)]
pub struct Function {
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub arrow_expr: Option<Expr>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Expr(Expr),
    Decl(Vec<(String, Option<Expr>)>),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    ForOf(String, Expr, Box<Stmt>),
    Return(Option<Expr>),
    Try(
        Box<Stmt>,
        Option<(Option<String>, Box<Stmt>)>,
        Option<Box<Stmt>>,
    ),
    Throw(Expr),
    Directive(String),
    Empty,
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn is(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Token::Punct(q)) if *q == p)
    }

    fn is_ident(&self, name: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(n)) if n == name)
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.is(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: &str) -> Result<(), String> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(format!("expected {p} at {:?}", self.peek()))
        }
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.tokens.get(self.pos).cloned() {
            Some(Token::Ident(n)) => {
                self.pos += 1;
                Ok(n)
            }
            other => Err(format!("expected identifier, got {other:?}")),
        }
    }

    pub fn program(&mut self) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::new();
        while self.peek().is_some() {
            out.push(self.statement()?);
        }
        Ok(out)
    }

    fn statement(&mut self) -> Result<Stmt, String> {
        match self.peek().cloned() {
            Some(Token::Directive(d)) => {
                self.pos += 1;
                Ok(Stmt::Directive(d))
            }
            Some(Token::Punct("{")) => {
                self.pos += 1;
                let mut body = Vec::new();
                while !self.eat("}") {
                    if self.peek().is_none() {
                        return Err("unterminated block".into());
                    }
                    body.push(self.statement()?);
                }
                Ok(Stmt::Block(body))
            }
            Some(Token::Punct(";")) => {
                self.pos += 1;
                Ok(Stmt::Empty)
            }
            Some(Token::Ident(word)) => match word.as_str() {
                "var" | "let" | "const" => {
                    self.pos += 1;
                    let decl = self.declarations()?;
                    self.eat(";");
                    Ok(decl)
                }
                "if" => {
                    self.pos += 1;
                    self.expect("(")?;
                    let cond = self.expression()?;
                    self.expect(")")?;
                    let then = self.statement()?;
                    let other = if self.is_ident("else") {
                        self.pos += 1;
                        Some(Box::new(self.statement()?))
                    } else {
                        None
                    };
                    Ok(Stmt::If(cond, Box::new(then), other))
                }
                "for" => {
                    self.pos += 1;
                    self.expect("(")?;
                    if matches!(self.peek(), Some(Token::Ident(w)) if w == "var" || w == "let" || w == "const")
                        && matches!(self.tokens.get(self.pos + 2), Some(Token::Ident(w)) if w == "of")
                    {
                        self.pos += 1;
                        let name = self.ident()?;
                        self.pos += 1;
                        let iter = self.expression()?;
                        self.expect(")")?;
                        let body = self.statement()?;
                        return Ok(Stmt::ForOf(name, iter, Box::new(body)));
                    }
                    let init = if self.eat(";") {
                        None
                    } else {
                        let s = if matches!(self.peek(), Some(Token::Ident(w)) if w == "var" || w == "let" || w == "const")
                        {
                            self.pos += 1;
                            self.declarations()?
                        } else {
                            Stmt::Expr(self.expression()?)
                        };
                        self.expect(";")?;
                        Some(Box::new(s))
                    };
                    let cond = if self.is(";") {
                        None
                    } else {
                        Some(self.expression()?)
                    };
                    self.expect(";")?;
                    let update = if self.is(")") {
                        None
                    } else {
                        Some(self.expression()?)
                    };
                    self.expect(")")?;
                    let body = self.statement()?;
                    Ok(Stmt::For(init, cond, update, Box::new(body)))
                }
                "function" if matches!(self.tokens.get(self.pos + 1), Some(Token::Ident(_))) => {
                    self.pos += 1;
                    let name = self.ident()?;
                    let f = self.function_rest()?;
                    Ok(Stmt::Decl(vec![(name, Some(Expr::Function(f)))]))
                }
                "try" => {
                    self.pos += 1;
                    let body = self.statement()?;
                    let mut handler = None;
                    if self.is_ident("catch") {
                        self.pos += 1;
                        let param = if self.eat("(") {
                            let p = self.ident()?;
                            self.expect(")")?;
                            Some(p)
                        } else {
                            None
                        };
                        handler = Some((param, Box::new(self.statement()?)));
                    }
                    let finally = if self.is_ident("finally") {
                        self.pos += 1;
                        Some(Box::new(self.statement()?))
                    } else {
                        None
                    };
                    Ok(Stmt::Try(Box::new(body), handler, finally))
                }
                "throw" => {
                    self.pos += 1;
                    let e = self.expression()?;
                    self.eat(";");
                    Ok(Stmt::Throw(e))
                }
                "return" => {
                    self.pos += 1;
                    let value = if self.is(";") || self.is("}") {
                        None
                    } else {
                        Some(self.expression()?)
                    };
                    self.eat(";");
                    Ok(Stmt::Return(value))
                }
                _ => self.expression_statement(),
            },
            _ => self.expression_statement(),
        }
    }

    fn expression_statement(&mut self) -> Result<Stmt, String> {
        let e = self.expression()?;
        self.eat(";");
        Ok(Stmt::Expr(e))
    }

    fn declarations(&mut self) -> Result<Stmt, String> {
        let mut out = Vec::new();
        loop {
            let name = self.ident()?;
            let init = if self.eat("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            out.push((name, init));
            if !self.eat(",") {
                break;
            }
        }
        Ok(Stmt::Decl(out))
    }

    fn function_rest(&mut self) -> Result<Rc<Function>, String> {
        self.expect("(")?;
        let mut params = Vec::new();
        while !self.eat(")") {
            params.push(self.ident()?);
            self.eat(",");
        }
        self.expect("{")?;
        let mut body = Vec::new();
        while !self.eat("}") {
            if self.peek().is_none() {
                return Err("unterminated function".into());
            }
            body.push(self.statement()?);
        }
        Ok(Rc::new(Function {
            params,
            body,
            arrow_expr: None,
        }))
    }

    pub fn expression(&mut self) -> Result<Expr, String> {
        let first = self.assignment()?;
        if self.is(",") && !self.in_args() {
            // Comma expressions evaluate left to right; keep the last.
            let mut items = vec![first];
            while self.eat(",") {
                items.push(self.assignment()?);
            }
            return Ok(Expr::Call(Box::new(Expr::Ident("__comma".into())), items));
        }
        Ok(first)
    }

    const fn in_args(&self) -> bool {
        false
    }

    fn assignment(&mut self) -> Result<Expr, String> {
        // Arrow functions: `() =>`, `x =>`, `(a, b) =>`.
        if let Some(f) = self.try_arrow()? {
            return Ok(f);
        }
        let left = self.conditional()?;
        for op in ["=", "+=", "-=", "*=", "/=", "%="] {
            if self.eat(op) {
                let right = self.assignment()?;
                let op: &'static str = PUNCTS.iter().find(|p| **p == op).copied().unwrap_or("=");
                return Ok(Expr::Assign(op, Box::new(left), Box::new(right)));
            }
        }
        Ok(left)
    }

    fn try_arrow(&mut self) -> Result<Option<Expr>, String> {
        if self.is_ident("async")
            && matches!(
                self.tokens.get(self.pos + 1),
                Some(Token::Ident(_) | Token::Punct("("))
            )
        {
            self.pos += 1;
        }
        let start = self.pos;
        let mut params = Vec::new();
        if let Some(Token::Ident(name)) = self.peek().cloned()
            && matches!(self.tokens.get(self.pos + 1), Some(Token::Punct("=>")))
        {
            params.push(name);
            self.pos += 2;
        } else if self.is("(") {
            self.pos += 1;
            let mut ok = true;
            while !self.eat(")") {
                match self.peek().cloned() {
                    Some(Token::Ident(n)) => {
                        params.push(n);
                        self.pos += 1;
                        self.eat(",");
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok || !self.eat("=>") {
                self.pos = start;
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
        if self.is("{") {
            self.pos += 1;
            let mut body = Vec::new();
            while !self.eat("}") {
                body.push(self.statement()?);
            }
            return Ok(Some(Expr::Function(Rc::new(Function {
                params,
                body,
                arrow_expr: None,
            }))));
        }
        let e = self.assignment()?;
        Ok(Some(Expr::Function(Rc::new(Function {
            params,
            body: Vec::new(),
            arrow_expr: Some(e),
        }))))
    }

    fn conditional(&mut self) -> Result<Expr, String> {
        let cond = self.logical_or()?;
        if self.eat("?") {
            let a = self.assignment()?;
            self.expect(":")?;
            let b = self.assignment()?;
            return Ok(Expr::Cond(Box::new(cond), Box::new(a), Box::new(b)));
        }
        Ok(cond)
    }

    fn logical_or(&mut self) -> Result<Expr, String> {
        let mut left = self.logical_and()?;
        while self.eat("||") {
            let right = self.logical_and()?;
            left = Expr::Logical("||", Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn logical_and(&mut self) -> Result<Expr, String> {
        let mut left = self.binary(0)?;
        while self.eat("&&") {
            let right = self.binary(0)?;
            left = Expr::Logical("&&", Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn binary(&mut self, level: usize) -> Result<Expr, String> {
        const LEVELS: [&[&str]; 4] = [
            &["===", "!==", "==", "!="],
            &["<=", ">=", "<", ">", "instanceof"],
            &["+", "-"],
            &["*", "/", "%"],
        ];
        if level == LEVELS.len() {
            return self.unary();
        }
        let mut left = self.binary(level + 1)?;
        loop {
            let op = LEVELS[level].iter().find(|op| {
                if **op == "instanceof" {
                    self.is_ident("instanceof")
                } else {
                    self.is(op)
                }
            });
            let Some(op) = op.copied() else {
                break;
            };
            self.pos += 1;
            let right = self.binary(level + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        for op in ["-", "+", "!"] {
            if self.eat(op) {
                let e = self.unary()?;
                let op: &'static str = PUNCTS.iter().find(|p| **p == op).copied().unwrap_or("-");
                return Ok(Expr::Unary(op, Box::new(e)));
            }
        }
        if self.is_ident("await") {
            self.pos += 1;
            return self.unary();
        }
        if self.is_ident("typeof") {
            self.pos += 1;
            let e = self.unary()?;
            return Ok(Expr::Unary("typeof", Box::new(e)));
        }
        if self.eat("++") {
            let e = self.unary()?;
            return Ok(Expr::Update("++", true, Box::new(e)));
        }
        if self.eat("--") {
            let e = self.unary()?;
            return Ok(Expr::Update("--", true, Box::new(e)));
        }
        let e = self.postfix()?;
        if self.eat("++") {
            return Ok(Expr::Update("++", false, Box::new(e)));
        }
        if self.eat("--") {
            return Ok(Expr::Update("--", false, Box::new(e)));
        }
        Ok(e)
    }

    fn arguments(&mut self) -> Result<Vec<Expr>, String> {
        let mut args = Vec::new();
        while !self.eat(")") {
            args.push(self.assignment()?);
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(args)
    }

    fn postfix(&mut self) -> Result<Expr, String> {
        let mut e = if self.is_ident("new") {
            self.pos += 1;
            let mut callee = self.primary()?;
            while self.eat(".") {
                callee = Expr::Member(Box::new(callee), self.ident()?);
            }
            let args = if self.eat("(") {
                self.arguments()?
            } else {
                Vec::new()
            };
            Expr::New(Box::new(callee), args)
        } else {
            self.primary()?
        };
        loop {
            if self.eat(".") || self.eat("?.") {
                e = Expr::Member(Box::new(e), self.ident()?);
            } else if self.eat("[") {
                let index = self.expression()?;
                self.expect("]")?;
                e = Expr::Index(Box::new(e), Box::new(index));
            } else if self.eat("(") {
                let args = self.arguments()?;
                e = Expr::Call(Box::new(e), args);
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.tokens.get(self.pos).cloned() {
            Some(Token::Num(n)) => {
                self.pos += 1;
                Ok(Expr::Num(n))
            }
            Some(Token::Str(s)) => {
                self.pos += 1;
                Ok(Expr::Str(s))
            }
            Some(Token::Ident(name)) => {
                self.pos += 1;
                if name == "function" {
                    if matches!(self.peek(), Some(Token::Ident(_))) {
                        self.pos += 1;
                    }
                    return Ok(Expr::Function(self.function_rest()?));
                }
                Ok(Expr::Ident(name))
            }
            Some(Token::Punct("(")) => {
                self.pos += 1;
                let e = self.expression()?;
                self.expect(")")?;
                Ok(e)
            }
            Some(Token::Punct("[")) => {
                self.pos += 1;
                let mut items = Vec::new();
                while !self.eat("]") {
                    items.push(self.assignment()?);
                    if !self.eat(",") {
                        self.expect("]")?;
                        break;
                    }
                }
                Ok(Expr::Array(items))
            }
            Some(Token::Punct("{")) => {
                self.pos += 1;
                let mut fields = Vec::new();
                while !self.eat("}") {
                    let key = match self.tokens.get(self.pos).cloned() {
                        Some(Token::Ident(k) | Token::Str(k)) => k,
                        Some(Token::Num(n)) => n.to_string(),
                        other => return Err(format!("bad object key {other:?}")),
                    };
                    self.pos += 1;
                    let value = if self.eat(":") {
                        self.assignment()?
                    } else {
                        Expr::Ident(key.clone())
                    };
                    fields.push((key, value));
                    if !self.eat(",") {
                        self.expect("}")?;
                        break;
                    }
                }
                Ok(Expr::Object(fields))
            }
            other => Err(format!("unexpected token {other:?}")),
        }
    }
}

#[derive(Clone)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Array(Rc<RefCell<Vec<Value>>>),
    Object(Rc<RefCell<BTreeMap<String, Value>>>),
    Function(Rc<Function>),
    Host(Rc<HostObj>),
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undefined => f.write_str("undefined"),
            Self::Null => f.write_str("null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Num(n) => write!(f, "{n}"),
            Self::Str(s) => write!(f, "{s:?}"),
            Self::Array(a) => write!(f, "{:?}", a.borrow()),
            Self::Object(_) => f.write_str("[object]"),
            Self::Function(_) => f.write_str("[function]"),
            Self::Host(h) => write!(f, "[host {}]", h.kind()),
        }
    }
}

impl Value {
    pub fn str(s: &str) -> Self {
        Self::Str(Rc::from(s))
    }

    pub fn to_number(&self) -> f64 {
        match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.0,
            Self::Bool(b) => f64::from(u8::from(*b)),
            Self::Num(n) => *n,
            Self::Str(s) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else if t == "Infinity" || t == "+Infinity" {
                    f64::INFINITY
                } else if t == "-Infinity" {
                    f64::NEG_INFINITY
                } else {
                    t.parse().unwrap_or(f64::NAN)
                }
            }
            Self::Array(a) => {
                let a = a.borrow();
                match a.as_slice() {
                    [] => 0.0,
                    [one] => one.to_number(),
                    _ => f64::NAN,
                }
            }
            _ => f64::NAN,
        }
    }

    pub fn to_js_string(&self) -> String {
        match self {
            Self::Undefined => "undefined".into(),
            Self::Null => "null".into(),
            Self::Bool(b) => b.to_string(),
            Self::Num(n) => number_to_string(*n),
            Self::Str(s) => s.to_string(),
            Self::Array(a) => a
                .borrow()
                .iter()
                .map(Self::to_js_string)
                .collect::<Vec<_>>()
                .join(","),
            Self::Object(_) => "[object Object]".into(),
            Self::Function(_) => "function".into(),
            Self::Host(h) => format!("[object {}]", h.kind()),
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Num(n) => *n != 0.0 && !n.is_nan(),
            Self::Str(s) => !s.is_empty(),
            _ => true,
        }
    }

    pub fn host(&self) -> Option<&HostObj> {
        match self {
            Self::Host(h) => Some(h),
            _ => None,
        }
    }
}

pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if n == n.trunc() && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

pub fn strict_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
        (Value::Object(x), Value::Object(y)) => Rc::ptr_eq(x, y),
        (Value::Host(x), Value::Host(y)) => Rc::ptr_eq(x, y) || x.same(y),
        _ => false,
    }
}

fn loose_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
        (Value::Num(_), Value::Str(_))
        | (Value::Str(_), Value::Num(_))
        | (Value::Bool(_), _)
        | (_, Value::Bool(_)) => a.to_number() == b.to_number(),
        _ => strict_equals(a, b),
    }
}

/// Why evaluation stopped.
#[derive(Debug, Clone)]
pub enum Flow {
    /// A JavaScript exception, by error name.
    Throw(String),
    /// A construct or API the harness does not model.
    Unsupported(String),
    /// A failed `@assert`.
    Fail(String),
    /// `return`.
    Return(Value),
}

pub type Res<T> = Result<T, Flow>;

pub fn unsupported<T>(what: impl Into<String>) -> Res<T> {
    Err(Flow::Unsupported(what.into()))
}

pub fn throw<T>(name: &str) -> Res<T> {
    Err(Flow::Throw(name.into()))
}

pub struct Interp {
    scopes: Vec<BTreeMap<String, Value>>,
    pub host: host::State,
    pub asserts: usize,
}

impl Interp {
    pub fn new(host: host::State) -> Self {
        let mut globals = BTreeMap::new();
        for name in host::GLOBALS {
            globals.insert(
                (*name).to_owned(),
                Value::Host(Rc::new(HostObj::Builtin(name))),
            );
        }
        globals.insert("undefined".into(), Value::Undefined);
        globals.insert("NaN".into(), Value::Num(f64::NAN));
        globals.insert("Infinity".into(), Value::Num(f64::INFINITY));
        globals.insert("true".into(), Value::Bool(true));
        globals.insert("false".into(), Value::Bool(false));
        globals.insert("null".into(), Value::Null);
        globals.insert("canvas".into(), Value::Host(Rc::new(HostObj::Canvas(0))));
        globals.insert("ctx".into(), Value::Host(Rc::new(HostObj::Context(0))));
        Self {
            scopes: vec![globals],
            host,
            asserts: 0,
        }
    }

    fn lookup(&self, name: &str) -> Res<Value> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Ok(v.clone());
            }
        }
        unsupported(format!("unknown identifier {name}"))
    }

    fn assign_name(&mut self, name: &str, value: Value) -> Res<()> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(slot) = scope.get_mut(name) {
                *slot = value;
                return Ok(());
            }
        }
        self.scopes[0].insert(name.to_owned(), value);
        Ok(())
    }

    pub fn run(&mut self, program: &[Stmt]) -> Res<()> {
        for stmt in program {
            self.exec(stmt)?;
        }
        Ok(())
    }

    fn exec(&mut self, stmt: &Stmt) -> Res<()> {
        match stmt {
            Stmt::Empty => Ok(()),
            Stmt::Expr(e) => self.eval(e).map(|_| ()),
            Stmt::Decl(decls) => {
                for (name, init) in decls {
                    let v = match init {
                        Some(e) => self.eval(e)?,
                        None => Value::Undefined,
                    };
                    self.scopes
                        .last_mut()
                        .expect("scope")
                        .insert(name.clone(), v);
                }
                Ok(())
            }
            Stmt::Block(body) => {
                self.scopes.push(BTreeMap::new());
                let r = body.iter().try_for_each(|s| self.exec(s));
                self.scopes.pop();
                r
            }
            Stmt::If(cond, then, other) => {
                if self.eval(cond)?.truthy() {
                    self.exec(then)
                } else if let Some(o) = other {
                    self.exec(o)
                } else {
                    Ok(())
                }
            }
            Stmt::For(init, cond, update, body) => {
                self.scopes.push(BTreeMap::new());
                let r = (|| {
                    if let Some(i) = init {
                        self.exec(i)?;
                    }
                    let mut guard = 0;
                    loop {
                        if let Some(c) = cond
                            && !self.eval(c)?.truthy()
                        {
                            break;
                        }
                        guard += 1;
                        if guard > 100_000 {
                            return unsupported("loop too long");
                        }
                        self.exec(body)?;
                        if let Some(u) = update {
                            self.eval(u)?;
                        }
                    }
                    Ok(())
                })();
                self.scopes.pop();
                r
            }
            Stmt::ForOf(name, iter, body) => {
                let items = match self.eval(iter)? {
                    Value::Array(a) => a.borrow().clone(),
                    other => return unsupported(format!("for...of over {other:?}")),
                };
                for item in items {
                    self.scopes.push(BTreeMap::from([(name.clone(), item)]));
                    let r = self.exec(body);
                    self.scopes.pop();
                    r?;
                }
                Ok(())
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Value::Undefined,
                };
                Err(Flow::Return(v))
            }
            Stmt::Try(body, handler, finally) => {
                let mut result = self.exec(body);
                if let (Err(Flow::Throw(name)), Some((param, handler))) = (&result, handler) {
                    let mut scope = BTreeMap::new();
                    if let Some(p) = param {
                        scope.insert(p.clone(), Value::str(name));
                    }
                    self.scopes.push(scope);
                    result = self.exec(handler);
                    self.scopes.pop();
                }
                if let Some(f) = finally {
                    self.exec(f)?;
                }
                result
            }
            Stmt::Throw(e) => {
                let v = self.eval(e)?;
                Err(Flow::Throw(v.to_js_string()))
            }
            Stmt::Directive(d) => crate::directive(self, d),
        }
    }

    pub fn call_function(&mut self, f: &Rc<Function>, args: Vec<Value>) -> Res<Value> {
        let mut scope = BTreeMap::new();
        for (i, p) in f.params.iter().enumerate() {
            scope.insert(p.clone(), args.get(i).cloned().unwrap_or(Value::Undefined));
        }
        self.scopes.push(scope);
        let r = if let Some(e) = &f.arrow_expr {
            self.eval(e)
        } else {
            match f.body.iter().try_for_each(|s| self.exec(s)) {
                Ok(()) => Ok(Value::Undefined),
                Err(Flow::Return(v)) => Ok(v),
                Err(e) => Err(e),
            }
        };
        self.scopes.pop();
        r
    }

    pub fn eval(&mut self, e: &Expr) -> Res<Value> {
        match e {
            Expr::Num(n) => Ok(Value::Num(*n)),
            Expr::Str(s) => Ok(Value::str(s)),
            Expr::Ident(name) => self.lookup(name),
            Expr::Array(items) => {
                let values = items
                    .iter()
                    .map(|i| self.eval(i))
                    .collect::<Res<Vec<_>>>()?;
                Ok(Value::Array(Rc::new(RefCell::new(values))))
            }
            Expr::Object(fields) => {
                let mut map = BTreeMap::new();
                for (k, v) in fields {
                    let value = self.eval(v)?;
                    map.insert(k.clone(), value);
                }
                Ok(Value::Object(Rc::new(RefCell::new(map))))
            }
            Expr::Function(f) => Ok(Value::Function(f.clone())),
            Expr::Member(obj, name) => {
                let o = self.eval(obj)?;
                self.get(&o, name)
            }
            Expr::Index(obj, index) => {
                let o = self.eval(obj)?;
                let i = self.eval(index)?;
                match (&o, &i) {
                    (Value::Array(a), Value::Num(n)) => Ok(a
                        .borrow()
                        .get(*n as usize)
                        .cloned()
                        .unwrap_or(Value::Undefined)),
                    (Value::Host(_), Value::Num(n)) => host::get_index(self, &o, *n),
                    _ => {
                        let key = i.to_js_string();
                        self.get(&o, &key)
                    }
                }
            }
            Expr::Call(callee, args) => {
                if let Expr::Ident(name) = callee.as_ref()
                    && name == "__comma"
                {
                    let mut last = Value::Undefined;
                    for a in args {
                        last = self.eval(a)?;
                    }
                    return Ok(last);
                }
                let values = args.iter().map(|a| self.eval(a)).collect::<Res<Vec<_>>>()?;
                match callee.as_ref() {
                    Expr::Member(obj, name) => {
                        let o = self.eval(obj)?;
                        self.call_method(&o, name, values)
                    }
                    other => {
                        let f = self.eval(other)?;
                        match f {
                            Value::Function(f) => self.call_function(&f, values),
                            Value::Host(h) => match h.as_ref() {
                                HostObj::Builtin(name) => host::call_global(self, name, values),
                                _ => unsupported("call of a host object"),
                            },
                            other => unsupported(format!("call of {other:?}")),
                        }
                    }
                }
            }
            Expr::New(callee, args) => {
                let values = args.iter().map(|a| self.eval(a)).collect::<Res<Vec<_>>>()?;
                let Expr::Ident(name) = callee.as_ref() else {
                    return unsupported("new of an expression");
                };
                host::construct(self, name, values)
            }
            Expr::Unary(op, inner) => {
                if *op == "typeof" {
                    let v = match self.eval(inner) {
                        Ok(v) => v,
                        Err(Flow::Unsupported(_)) => Value::Undefined,
                        Err(e) => return Err(e),
                    };
                    let t = match v {
                        Value::Undefined => "undefined",
                        Value::Null | Value::Array(_) | Value::Object(_) | Value::Host(_) => {
                            "object"
                        }
                        Value::Bool(_) => "boolean",
                        Value::Num(_) => "number",
                        Value::Str(_) => "string",
                        Value::Function(_) => "function",
                    };
                    return Ok(Value::str(t));
                }
                let v = self.eval(inner)?;
                Ok(match *op {
                    "-" => Value::Num(-v.to_number()),
                    "+" => Value::Num(v.to_number()),
                    _ => Value::Bool(!v.truthy()),
                })
            }
            Expr::Binary(op, a, b) => {
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                Ok(binary(op, &x, &y))
            }
            Expr::Logical(op, a, b) => {
                let x = self.eval(a)?;
                if (*op == "||") == x.truthy() {
                    Ok(x)
                } else {
                    self.eval(b)
                }
            }
            Expr::Cond(c, a, b) => {
                if self.eval(c)?.truthy() {
                    self.eval(a)
                } else {
                    self.eval(b)
                }
            }
            Expr::Assign(op, target, value) => {
                let mut v = self.eval(value)?;
                if *op != "=" {
                    let old = self.eval(target)?;
                    v = binary(&op[..1], &old, &v);
                }
                self.store(target, v.clone())?;
                Ok(v)
            }
            Expr::Update(op, prefix, target) => {
                let old = self.eval(target)?.to_number();
                let new = if *op == "++" { old + 1.0 } else { old - 1.0 };
                self.store(target, Value::Num(new))?;
                Ok(Value::Num(if *prefix { new } else { old }))
            }
        }
    }

    fn store(&mut self, target: &Expr, v: Value) -> Res<()> {
        match target {
            Expr::Ident(name) => self.assign_name(name, v),
            Expr::Member(obj, name) => {
                let o = self.eval(obj)?;
                self.set(&o, name, v)
            }
            Expr::Index(obj, index) => {
                let o = self.eval(obj)?;
                let i = self.eval(index)?;
                match (&o, &i) {
                    (Value::Array(a), Value::Num(n)) => {
                        let n = *n as usize;
                        let mut a = a.borrow_mut();
                        if a.len() <= n {
                            a.resize(n + 1, Value::Undefined);
                        }
                        a[n] = v;
                        Ok(())
                    }
                    (Value::Host(_), Value::Num(n)) => host::set_index(self, &o, *n, v),
                    _ => {
                        let key = i.to_js_string();
                        self.set(&o, &key, v)
                    }
                }
            }
            _ => unsupported("assignment target"),
        }
    }

    pub fn get(&mut self, o: &Value, name: &str) -> Res<Value> {
        match o {
            Value::Array(a) => {
                if name == "length" {
                    Ok(Value::Num(a.borrow().len() as f64))
                } else {
                    unsupported(format!("array property {name}"))
                }
            }
            Value::Str(s) => {
                if name == "length" {
                    Ok(Value::Num(s.encode_utf16().count() as f64))
                } else {
                    unsupported(format!("string property {name}"))
                }
            }
            Value::Object(map) => Ok(map.borrow().get(name).cloned().unwrap_or(Value::Undefined)),
            Value::Host(_) => host::get(self, o, name),
            Value::Undefined | Value::Null => throw("TypeError"),
            _ => unsupported(format!("property {name} of {o:?}")),
        }
    }

    fn set(&mut self, o: &Value, name: &str, v: Value) -> Res<()> {
        match o {
            Value::Object(map) => {
                map.borrow_mut().insert(name.to_owned(), v);
                Ok(())
            }
            Value::Host(_) => host::set(self, o, name, v),
            _ => unsupported(format!("set {name} on {o:?}")),
        }
    }

    pub fn call_method(&mut self, o: &Value, name: &str, args: Vec<Value>) -> Res<Value> {
        match o {
            Value::Array(a) => match name {
                "push" => {
                    a.borrow_mut().extend(args);
                    Ok(Value::Num(a.borrow().len() as f64))
                }
                "forEach" => {
                    let Some(Value::Function(f)) = args.first().cloned() else {
                        return unsupported("forEach callback");
                    };
                    let items = a.borrow().clone();
                    for (i, item) in items.into_iter().enumerate() {
                        self.call_function(&f, vec![item, Value::Num(i as f64)])?;
                    }
                    Ok(Value::Undefined)
                }
                _ => unsupported(format!("array method {name}")),
            },
            Value::Object(map) => {
                let f = map.borrow().get(name).cloned();
                match f {
                    Some(Value::Function(f)) => self.call_function(&f, args),
                    _ => unsupported(format!("object method {name}")),
                }
            }
            Value::Host(_) => host::call_method(self, o, name, args),
            Value::Undefined | Value::Null => throw("TypeError"),
            _ => unsupported(format!("method {name} of {o:?}")),
        }
    }
}

fn binary(op: &str, x: &Value, y: &Value) -> Value {
    match op {
        "+" => {
            if matches!(x, Value::Str(_)) || matches!(y, Value::Str(_)) {
                Value::str(&(x.to_js_string() + &y.to_js_string()))
            } else {
                Value::Num(x.to_number() + y.to_number())
            }
        }
        "-" => Value::Num(x.to_number() - y.to_number()),
        "*" => Value::Num(x.to_number() * y.to_number()),
        "/" => Value::Num(x.to_number() / y.to_number()),
        "%" => Value::Num(x.to_number() % y.to_number()),
        "<" => Value::Bool(x.to_number() < y.to_number()),
        ">" => Value::Bool(x.to_number() > y.to_number()),
        "<=" => Value::Bool(x.to_number() <= y.to_number()),
        ">=" => Value::Bool(x.to_number() >= y.to_number()),
        "===" => Value::Bool(strict_equals(x, y)),
        "!==" => Value::Bool(!strict_equals(x, y)),
        "==" => Value::Bool(loose_equals(x, y)),
        "!=" => Value::Bool(!loose_equals(x, y)),
        "instanceof" => Value::Bool(match (x, y) {
            (Value::Host(h), Value::Host(c)) => match c.as_ref() {
                HostObj::Builtin(name) => h.instance_of(name),
                _ => false,
            },
            _ => false,
        }),
        _ => Value::Undefined,
    }
}
