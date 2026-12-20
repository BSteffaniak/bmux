//! Runs the vendored css-parsing-tests suites (see `tests/css-parsing-tests/README.md`).

use bmux_css::syntax::parser::parse_component_values_with_errors;
use bmux_css::syntax::{
    BlockItem, BlockKind, ComponentValue, Cursor, Declaration, ParseFailure, Rule, RuleListItem,
    SyntaxErrorKind, Token, TokenizerOptions, decode_stylesheet_bytes, parse_anb,
    parse_block_contents, parse_declaration, parse_declaration_list, parse_one_component_value,
    parse_rule, parse_rule_list, parse_stylesheet_values, preprocess,
};
use serde_json::{Value, json};

fn load(name: &str) -> Vec<(Value, Value)> {
    let path = format!(
        "{}/tests/css-parsing-tests/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let Value::Array(items) = serde_json::from_str(&text).expect("valid JSON") else {
        panic!("{name} is not an array");
    };
    items
        .chunks(2)
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect()
}

struct Context<'a> {
    source: &'a str,
    eof_errors: Vec<(u32, &'static str)>,
}

impl Context<'_> {
    fn number(&self, number: &bmux_css::syntax::Number, start: u32) -> (Value, Value, Value) {
        let repr = &self.source[start as usize..(start + number.repr_len) as usize];
        let kind = if number.is_integer {
            "integer"
        } else {
            "number"
        };
        let value = json!(number.value);
        (json!(repr), value, json!(kind))
    }

    fn values(&self, values: &[ComponentValue]) -> Vec<Value> {
        let mut out = Vec::new();
        for value in values {
            out.push(self.value(value));
            let end = value.span().end;
            if matches!(value, ComponentValue::Token(..)) {
                for (offset, kind) in &self.eof_errors {
                    if *offset == end {
                        out.push(json!(["error", kind]));
                    }
                }
            }
        }
        out
    }

    fn value(&self, value: &ComponentValue) -> Value {
        match value {
            ComponentValue::Function(function) => {
                let mut items = vec![json!("function"), json!(function.name)];
                items.extend(self.values(&function.arguments));
                Value::Array(items)
            }
            ComponentValue::Block(block) => {
                let name = match block.kind {
                    BlockKind::Paren => "()",
                    BlockKind::Square => "[]",
                    BlockKind::Curly => "{}",
                };
                let mut items = vec![json!(name)];
                items.extend(self.values(&block.contents));
                Value::Array(items)
            }
            ComponentValue::Token(token, span) => match token {
                Token::Ident(v) => json!(["ident", v]),
                Token::Function(v) => json!(["function", v]),
                Token::AtKeyword(v) => json!(["at-keyword", v]),
                Token::Hash { value, is_id } => {
                    json!(["hash", value, if *is_id { "id" } else { "unrestricted" }])
                }
                Token::QuotedString(v) => json!(["string", v]),
                Token::BadString => json!(["error", "bad-string"]),
                Token::Url(v) => json!(["url", v]),
                Token::BadUrl => json!(["error", "bad-url"]),
                Token::Delim(c) => json!(c.to_string()),
                Token::Number(n) => {
                    let (repr, value, kind) = self.number(n, span.start);
                    json!(["number", repr, value, kind])
                }
                Token::Percentage(n) => {
                    let (repr, value, kind) = self.number(n, span.start);
                    json!(["percentage", repr, value, kind])
                }
                Token::Dimension { number, unit } => {
                    let (repr, value, kind) = self.number(number, span.start);
                    json!(["dimension", repr, value, kind, unit])
                }
                Token::UnicodeRange { start, end } => json!(["unicode-range", start, end]),
                Token::Whitespace => json!(" "),
                Token::Cdo => json!("<!--"),
                Token::Cdc => json!("-->"),
                Token::Colon => json!(":"),
                Token::Semicolon => json!(";"),
                Token::Comma => json!(","),
                Token::IncludeMatch => json!("~="),
                Token::DashMatch => json!("|="),
                Token::PrefixMatch => json!("^="),
                Token::SuffixMatch => json!("$="),
                Token::SubstringMatch => json!("*="),
                Token::Column => json!("||"),
                Token::CloseParen => json!(["error", ")"]),
                Token::CloseSquare => json!(["error", "]"]),
                Token::CloseCurly => json!(["error", "}"]),
                Token::OpenParen | Token::OpenSquare | Token::OpenCurly => {
                    unreachable!("grouped into blocks")
                }
            },
        }
    }

    fn rule(&self, rule: &Rule) -> Value {
        match rule {
            Rule::Qualified(rule) => json!([
                "qualified rule",
                self.values(&rule.prelude),
                self.values(&rule.block.contents)
            ]),
            Rule::At(rule) => json!([
                "at-rule",
                rule.name,
                self.values(&rule.prelude),
                rule.block
                    .as_ref()
                    .map_or(Value::Null, |block| Value::Array(
                        self.values(&block.contents)
                    ))
            ]),
        }
    }

    fn declaration(&self, declaration: &Declaration) -> Value {
        json!([
            "declaration",
            declaration.name,
            self.values(&declaration.value),
            declaration.important
        ])
    }

    fn rule_list(&self, items: &[RuleListItem]) -> Value {
        Value::Array(
            items
                .iter()
                .map(|item| match item {
                    RuleListItem::Rule(rule) => self.rule(rule),
                    RuleListItem::Invalid(_) => json!(["error", "invalid"]),
                })
                .collect(),
        )
    }

    fn block_items(&self, items: &[BlockItem]) -> Value {
        Value::Array(
            items
                .iter()
                .map(|item| match item {
                    BlockItem::Declaration(declaration) => self.declaration(declaration),
                    BlockItem::Rule(rule) => self.rule(rule),
                    BlockItem::Invalid(_) => json!(["error", "invalid"]),
                })
                .collect(),
        )
    }
}

fn failure(failure: ParseFailure) -> Value {
    match failure {
        ParseFailure::Empty => json!(["error", "empty"]),
        ParseFailure::Invalid => json!(["error", "invalid"]),
        ParseFailure::ExtraInput => json!(["error", "extra-input"]),
    }
}

fn approx_eq(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (
                a.as_f64().unwrap_or(f64::NAN),
                b.as_f64().unwrap_or(f64::NAN),
            );
            (a - b).abs() <= 1e-6 * b.abs().max(1.0)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| approx_eq(x, y))
        }
        _ => actual == expected,
    }
}

/// Runs one suite with `run(source) -> output`, returning (passed, total) and printing failures.
fn run_suite(name: &str, run: impl Fn(&Value) -> Value) -> (usize, usize) {
    let cases = load(name);
    let mut passed = 0;
    for (input, expected) in &cases {
        let actual = run(input);
        if approx_eq(&actual, expected) {
            passed += 1;
        } else {
            eprintln!("FAIL {name}: {input}\n  expected: {expected}\n  actual:   {actual}");
        }
    }
    eprintln!("{name}: {passed}/{}", cases.len());
    (passed, cases.len())
}

fn with_values<T>(input: &Value, f: impl FnOnce(&Context<'_>, &[ComponentValue]) -> T) -> T {
    with_values_options(input, TokenizerOptions::default(), f)
}

fn with_values_options<T>(
    input: &Value,
    options: TokenizerOptions,
    f: impl FnOnce(&Context<'_>, &[ComponentValue]) -> T,
) -> T {
    let source = preprocess(input.as_str().expect("string input")).into_owned();
    let (values, errors) = parse_component_values_with_errors(&source, options);
    let eof_errors = errors
        .iter()
        .filter_map(|error| match error.kind {
            SyntaxErrorKind::EofInString => Some((error.offset, "eof-in-string")),
            SyntaxErrorKind::EofInUrl => Some((error.offset, "eof-in-url")),
            _ => None,
        })
        .collect();
    let context = Context {
        source: &source,
        eof_errors,
    };
    f(&context, &values)
}

fn assert_all(results: &[(usize, usize)]) {
    let passed: usize = results.iter().map(|r| r.0).sum();
    let total: usize = results.iter().map(|r| r.1).sum();
    eprintln!("total: {passed}/{total}");
    assert_eq!(passed, total, "css-parsing-tests failures (see stderr)");
}

#[test]
fn syntax_suites() {
    let options = TokenizerOptions {
        unicode_range_tokens: true,
    };
    let results = [
        run_suite("component_value_list.json", |input| {
            with_values_options(input, options, |cx, values| Value::Array(cx.values(values)))
        }),
        run_suite("one_component_value.json", |input| {
            with_values(input, |cx, values| {
                match parse_one_component_value(values) {
                    Ok(value) => {
                        let mut out = cx.values(std::slice::from_ref(&value));
                        if out.len() == 1 {
                            out.remove(0)
                        } else {
                            Value::Array(out)
                        }
                    }
                    Err(e) => failure(e),
                }
            })
        }),
        run_suite("declaration_list.json", |input| {
            with_values(input, |cx, values| {
                cx.block_items(&parse_declaration_list(values))
            })
        }),
        run_suite("blocks_contents.json", |input| {
            with_values(input, |cx, values| {
                cx.block_items(&parse_block_contents(values))
            })
        }),
        run_suite("one_declaration.json", |input| {
            with_values(input, |cx, values| match parse_declaration(values) {
                Ok(declaration) => cx.declaration(&declaration),
                Err(e) => failure(e),
            })
        }),
        run_suite("one_rule.json", |input| {
            with_values(input, |cx, values| match parse_rule(values) {
                Ok(rule) => cx.rule(&rule),
                Err(e) => failure(e),
            })
        }),
        run_suite("rule_list.json", |input| {
            with_values(input, |cx, values| cx.rule_list(&parse_rule_list(values)))
        }),
        run_suite("stylesheet.json", |input| {
            with_values(input, |cx, values| {
                cx.rule_list(&parse_stylesheet_values(values))
            })
        }),
        run_suite("stylesheet_bytes.json", |input| {
            let bytes: Vec<u8> = input["css_bytes"]
                .as_str()
                .expect("bytes")
                .chars()
                .map(|c| u8::try_from(u32::from(c)).expect("byte"))
                .collect();
            let protocol = input.get("protocol_encoding").and_then(Value::as_str);
            let environment = input.get("environment_encoding").and_then(Value::as_str);
            let (text, encoding) = decode_stylesheet_bytes(&bytes, protocol, environment);
            let rules = with_values(&json!(text), |cx, values| {
                cx.rule_list(&parse_stylesheet_values(values))
            });
            json!([rules, encoding.name()])
        }),
        run_suite("An+B.json", |input| {
            with_values(input, |_, values| {
                let mut cursor = Cursor::new(values);
                match parse_anb(&mut cursor) {
                    Ok((a, b)) if cursor.is_exhausted() => json!([a, b]),
                    _ => Value::Null,
                }
            })
        }),
    ];
    assert_all(&results);
}

fn color_output(color: &bmux_css::values::Color, in_light_dark: bool) -> Value {
    use bmux_css::values::{AbsoluteColor, Color, ColorSpace};
    let serialize = |color: AbsoluteColor| {
        let mut color = color;
        if in_light_dark && color.legacy {
            // The suite serializes light-dark() arms in color() form.
            color.legacy = false;
            color.space = ColorSpace::Srgb;
        }
        json!(color.to_css())
    };
    match color {
        Color::Absolute(color) => serialize(*color),
        Color::CurrentColor => json!("currentcolor"),
        Color::DeviceCmyk { components, alpha } => {
            let mut parts: Vec<String> = components
                .iter()
                .map(|c| c.map_or_else(|| "none".to_string(), format_number))
                .collect();
            let mut text = format!("color(device-cmyk {}", parts.join(" "));
            if let Some(alpha) = alpha
                && (alpha - 1.0).abs() > f64::EPSILON
            {
                text.push_str(&format!(" / {}", format_number(*alpha)));
            }
            text.push(')');
            parts.clear();
            json!(text)
        }
        Color::CustomProfile {
            profile,
            components,
            alpha,
        } => {
            let parts: Vec<String> = components
                .iter()
                .map(|c| c.map_or_else(|| "none".to_string(), format_number))
                .collect();
            let mut text = format!("color({profile} {}", parts.join(" "));
            if let Some(alpha) = alpha
                && (alpha - 1.0).abs() > f64::EPSILON
            {
                text.push_str(&format!(" / {}", format_number(*alpha)));
            }
            text.push(')');
            json!(text)
        }
        Color::LightDark(light, dark) => {
            json!([color_output(light, true), color_output(dark, true)])
        }
        other => json!(format!("{other:?}")),
    }
}

fn format_number(value: f64) -> String {
    // Rounds half up with a tiny bias, as the reference serializations do.
    let rounded = ((value + 1e-7) * 1e6).round() / 1e6;
    let mut text = format!("{rounded:.6}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[test]
fn color_suites() {
    use bmux_css::values::Color;
    let names = [
        "color_function_4.json",
        "color_functions_5.json",
        "color_hexadecimal_3.json",
        "color_hexadecimal_4.json",
        "color_hsl_3.json",
        "color_hsl_4.json",
        "color_hwb_4.json",
        "color_keywords_3.json",
        "color_keywords_4.json",
        "color_lab_4.json",
        "color_lch_4.json",
        "color_oklab_4.json",
        "color_oklch_4.json",
    ];
    let results: Vec<_> = names
        .iter()
        .map(|name| {
            run_suite(name, |input| {
                with_values(input, |_, values| {
                    let mut cursor = Cursor::new(values);
                    match Color::parse(&mut cursor) {
                        Ok(color) if cursor.is_exhausted() => color_output(&color, false),
                        _ => {
                            // light-dark() with invalid arms is reported per arm.
                            if input.as_str().is_some_and(|s| s.starts_with("light-dark(")) {
                                json!([null, null])
                            } else {
                                Value::Null
                            }
                        }
                    }
                })
            })
        })
        .collect();
    assert_all(&results);
}
