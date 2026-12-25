//! The values of enum members, as far as other members need them.

use crate::lexer::{Kind, Lexer, Token};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Number(f64),
    /// Some string: only that it is one matters.
    Text,
}

/// Finds the value of a member of an enum, or of the one being read.
type Lookup<'l> = dyn Fn(Option<&str>, &str) -> Option<Value> + 'l;

/// The value of an expression, if TypeScript takes it for a constant.
pub fn evaluate(source: &str, lookup: &Lookup<'_>) -> Option<Value> {
    let mut lexer = Lexer::new(source);
    let token = lexer.next().ok()?;
    let mut evaluator = Evaluator {
        lexer,
        token,
        lookup,
        depth: 0,
    };
    let value = evaluator.binary(0)?;
    let ends = evaluator.token.kind == Kind::End
        || evaluator.token.is_word("as")
        || evaluator.token.is_word("satisfies");
    ends.then_some(value)
}

struct Evaluator<'a, 'l> {
    lexer: Lexer<'a>,
    token: Token<'a>,
    lookup: &'l Lookup<'l>,
    depth: usize,
}

const MAX_DEPTH: usize = 100;

fn precedence(operator: &str) -> Option<u8> {
    Some(match operator {
        "|" => 1,
        "^" => 2,
        "&" => 3,
        "<<" | ">>" | ">>>" => 4,
        "+" | "-" => 5,
        "*" | "/" | "%" => 6,
        "**" => 7,
        _ => return None,
    })
}

/// `ToUint32` of JavaScript.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It is in range.
fn to_bits(number: f64) -> u32 {
    if number.is_finite() {
        number.trunc().rem_euclid(4_294_967_296.0) as u32
    } else {
        0
    }
}

fn apply(operator: &str, a: f64, b: f64) -> f64 {
    let (left, right) = (to_bits(a), to_bits(b));
    match operator {
        "|" => f64::from((left | right).cast_signed()),
        "^" => f64::from((left ^ right).cast_signed()),
        "&" => f64::from((left & right).cast_signed()),
        "<<" => f64::from((left << (right & 31)).cast_signed()),
        ">>" => f64::from(left.cast_signed() >> (right & 31)),
        ">>>" => f64::from(left >> (right & 31)),
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => a / b,
        "%" => a % b,
        // JavaScript has no number for these; IEEE 754 says 1.
        _ if b.is_nan() || (b.is_infinite() && a.abs().to_bits() == 1.0_f64.to_bits()) => f64::NAN,
        _ => a.powf(b),
    }
}

impl Evaluator<'_, '_> {
    fn bump(&mut self) -> Option<()> {
        self.token = self.lexer.next().ok()?;
        Some(())
    }

    fn binary(&mut self, above: u8) -> Option<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut left = self.unary()?;
        loop {
            if self.token.is(">") {
                self.token = self.lexer.joined_angles(self.token);
            }
            let operator = self.token.text;
            let Some(binds) = precedence(operator).filter(|binds| *binds > above) else {
                self.depth -= 1;
                return Some(left);
            };
            self.bump()?;
            // `**` groups to the right.
            let right = self.binary(if operator == "**" { binds - 1 } else { binds })?;
            left = match (left, right) {
                (Value::Number(a), Value::Number(b)) => Value::Number(apply(operator, a, b)),
                _ if operator == "+" => Value::Text,
                _ => return None,
            };
        }
    }

    fn unary(&mut self) -> Option<Value> {
        let mut signs = Vec::new();
        while self.token.is("-") || self.token.is("+") || self.token.is("~") {
            signs.push(self.token.text);
            self.bump()?;
        }
        let mut value = self.primary()?;
        for sign in signs.into_iter().rev() {
            let Value::Number(number) = value else {
                return None;
            };
            value = Value::Number(match sign {
                "-" => -number,
                "~" => f64::from((!to_bits(number)).cast_signed()),
                _ => number,
            });
        }
        Some(value)
    }

    fn primary(&mut self) -> Option<Value> {
        let token = self.token;
        let value = match token.kind {
            Kind::Number => Value::Number(number(token.text)?),
            Kind::String => Value::Text,
            Kind::Template => {
                while !self.lexer.template(token.start).ok()? {
                    self.bump()?;
                    self.binary(0)?;
                    if !self.token.is("}") {
                        return None;
                    }
                }
                Value::Text
            }
            Kind::Name => return self.named(),
            _ if token.is("(") => {
                self.bump()?;
                let value = self.binary(0)?;
                if !self.token.is(")") {
                    return None;
                }
                value
            }
            _ => return None,
        };
        self.bump()?;
        Some(value)
    }

    /// `A`, `E.A` or `E["A"]`
    fn named(&mut self) -> Option<Value> {
        let first = self.token.text;
        self.bump()?;
        if self.token.is(".") {
            self.bump()?;
            let member = self.token;
            self.bump()?;
            return (self.lookup)(Some(first), member.text);
        }
        if self.token.is("[") {
            self.bump()?;
            let member = self.token;
            if member.kind != Kind::String {
                return None;
            }
            self.bump()?;
            if !self.token.is("]") {
                return None;
            }
            self.bump()?;
            return (self.lookup)(Some(first), &member.text[1..member.text.len() - 1]);
        }
        (self.lookup)(None, first).or(match first {
            "Infinity" => Some(Value::Number(f64::INFINITY)),
            "NaN" => Some(Value::Number(f64::NAN)),
            _ => None,
        })
    }
}

fn number(text: &str) -> Option<f64> {
    let text = text.replace('_', "").to_ascii_lowercase();
    let radix = match text.get(..2) {
        Some("0x") => 16,
        Some("0o") => 8,
        Some("0b") => 2,
        _ => return text.parse().ok(),
    };
    text[2..].chars().try_fold(0.0, |value, digit| {
        Some(f64::from(radix).mul_add(value, f64::from(digit.to_digit(radix)?)))
    })
}
