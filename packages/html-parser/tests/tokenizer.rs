//! The html5lib tokenizer conformance suite (`tests/data/html5lib-tests/tokenizer`).
//!
//! Every test runs once per initial state, twice: with the whole input at once and fed one
//! character at a time. Tokens and parse errors (code, line, column) must match exactly.

use std::path::PathBuf;

use bmux_html_parser::{
    ParseError, Position, RunResult, SinkResult, State, TagKind, Token, TokenSink, Tokenizer,
    TokenizerOpts,
};
use serde_json::{Value, json};

#[derive(Default)]
struct Collector {
    tokens: Vec<Value>,
    errors: Vec<Value>,
}

impl TokenSink for Collector {
    fn process_token(&mut self, token: Token<'_>, _: Position) -> SinkResult {
        let text = |s: &str, tokens: &mut Vec<Value>| {
            if let Some(last) = tokens.last_mut()
                && last[0] == "Character"
            {
                let joined = format!("{}{s}", last[1].as_str().unwrap_or_default());
                last[1] = Value::String(joined);
                return;
            }
            tokens.push(json!(["Character", s]));
        };
        match token {
            Token::Doctype(doctype) => self.tokens.push(json!([
                "DOCTYPE",
                doctype.name,
                doctype.public_id,
                doctype.system_id,
                !doctype.force_quirks
            ])),
            Token::Tag(tag) => {
                let mut attrs = serde_json::Map::new();
                for attr in &tag.attrs {
                    attrs.insert(attr.name.local.clone(), Value::String(attr.value.clone()));
                }
                match tag.kind {
                    TagKind::Start if tag.self_closing => {
                        self.tokens.push(json!(["StartTag", tag.name, attrs, true]));
                    }
                    TagKind::Start => self.tokens.push(json!(["StartTag", tag.name, attrs])),
                    TagKind::End => self.tokens.push(json!(["EndTag", tag.name])),
                }
            }
            Token::Comment(data) => self.tokens.push(json!(["Comment", data])),
            Token::ProcessingInstruction { target, data } => {
                self.tokens
                    .push(json!(["ProcessingInstruction", target, data]));
            }
            Token::Characters(s) => text(s, &mut self.tokens),
            Token::NullCharacter => text("\0", &mut self.tokens),
            Token::Eof => {}
        }
        SinkResult::Continue
    }

    fn parse_error(&mut self, error: ParseError) {
        self.errors.push(json!({
            "code": error.code,
            "line": error.position.line,
            "col": error.position.column,
        }));
    }
}

/// Undo the extra `\uHHHH` escaping of `doubleEscaped` tests. `None` when the text holds a
/// lone surrogate, which a Rust string (Unicode scalar values) cannot represent.
fn unescape(text: &str) -> Option<String> {
    let mut units: Vec<u16> = Vec::new();
    let mut chars = text.chars().peekable();
    let mut out = String::new();
    let flush = |units: &mut Vec<u16>, out: &mut String| -> Option<()> {
        for ch in char::decode_utf16(units.drain(..)) {
            out.push(ch.ok()?);
        }
        Some(())
    };
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'u') {
            chars.next();
            let hex: String = chars.by_ref().take(4).collect();
            units.push(u16::from_str_radix(&hex, 16).ok()?);
        } else {
            flush(&mut units, &mut out)?;
            out.push(ch);
        }
    }
    flush(&mut units, &mut out)?;
    Some(out)
}

fn unescape_value(value: &Value) -> Option<Value> {
    Some(match value {
        Value::String(s) => Value::String(unescape(s)?),
        Value::Array(items) => {
            Value::Array(items.iter().map(unescape_value).collect::<Option<_>>()?)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Some((unescape(k)?, unescape_value(v)?)))
                .collect::<Option<_>>()?,
        ),
        other => other.clone(),
    })
}

fn state_named(name: &str) -> State {
    match name {
        "Data state" => State::Data,
        "PLAINTEXT state" => State::Plaintext,
        "RCDATA state" => State::Rcdata,
        "RAWTEXT state" => State::Rawtext,
        "Script data state" => State::ScriptData,
        "CDATA section state" => State::CdataSection,
        other => panic!("unknown state {other}"),
    }
}

fn tokenize(input: &str, state: State, last_start_tag: Option<&str>, chunked: bool) -> Collector {
    let mut tokenizer = Tokenizer::new(
        Collector::default(),
        TokenizerOpts {
            exact_errors: true,
            initial_state: state,
            last_start_tag: last_start_tag.map(str::to_string),
        },
    );
    if chunked {
        for ch in input.chars() {
            tokenizer.feed(ch.encode_utf8(&mut [0; 4]));
            assert_eq!(tokenizer.run(), RunResult::NeedInput);
        }
    } else {
        tokenizer.feed(input);
    }
    tokenizer.end();
    assert_eq!(tokenizer.run(), RunResult::Done);
    tokenizer.sink
}

#[test]
fn html5lib_tokenizer() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/html5lib-tests/tokenizer");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "test"))
        .collect();
    files.sort();
    let (mut passed, mut failed, mut unrepresentable) = (0, 0, 0);
    let mut failures = Vec::new();
    for path in &files {
        let json: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let tests = json
            .get("tests")
            .or_else(|| json.get("xmlViolationTests"))
            .and_then(Value::as_array)
            .unwrap();
        let xml_violation = json.get("xmlViolationTests").is_some();
        for test in tests {
            if xml_violation {
                // These expect the infoset coercion of HTML §13.2.9, not tokenizer output.
                unrepresentable += 1;
                continue;
            }
            let double = test["doubleEscaped"].as_bool().unwrap_or(false);
            let input = test["input"].as_str().unwrap();
            let (input, expected) = if double {
                match (unescape(input), unescape_value(&test["output"])) {
                    (Some(input), Some(output)) => (input, output),
                    _ => {
                        unrepresentable += 1;
                        continue;
                    }
                }
            } else {
                (input.to_string(), test["output"].clone())
            };
            let expected_errors = test.get("errors").cloned().unwrap_or_else(|| json!([]));
            let states: Vec<State> = test["initialStates"].as_array().map_or_else(
                || vec![State::Data],
                |states| {
                    states
                        .iter()
                        .map(|s| state_named(s.as_str().unwrap()))
                        .collect()
                },
            );
            let last = test["lastStartTag"].as_str();
            for state in states {
                for chunked in [false, true] {
                    let result = tokenize(&input, state, last, chunked);
                    let tokens = Value::Array(result.tokens);
                    let errors = Value::Array(result.errors);
                    if tokens == expected && errors == expected_errors {
                        passed += 1;
                    } else {
                        failed += 1;
                        if failures.len() < 40 {
                            failures.push(format!(
                                "{}: {} [{state:?}{}]\n  input:    {input:?}\n  expected: {expected}\n  actual:   {tokens}\n  exp err:  {expected_errors}\n  act err:  {errors}",
                                path.file_name().unwrap().to_string_lossy(),
                                test["description"],
                                if chunked { ", chunked" } else { "" },
                            ));
                        }
                    }
                }
            }
        }
    }
    println!(
        "html5lib tokenizer: {passed} passed, {failed} failed, {unrepresentable} not applicable"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
