//! Shaders in GLSL as Ghostty and Shadertoy have them: `mainImage(out vec4, in vec2)` with
//! `iChannel0`, `iTime` and the other `i…` uniforms.
//!
//! naga reads Vulkan's GLSL, which separates textures from samplers. The source is changed as
//! little as that needs, token by token, and every change remembers where it was, so errors
//! name places in the author's file:
//!
//! - `texture2D(...)`, the old name, becomes `texture(...)`;
//! - a function's `sampler2D` parameter becomes a `texture2D`, joined with the sampler where the
//!   function uses it;
//! - global variables that start with more than plain numbers are set by functions, which run
//!   before the shader does: naga works such a value out, and drops it;
//! - `isnan` and `isinf`, which WGSL lacks, become functions that look at the bits;
//! - `#version`, `#extension` and `#pragma` lines and declarations of the uniforms that exist
//!   anyway go away.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Range;

use crate::compile::{
    BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME, GLSL_CHANNELS,
};
use crate::limits::Limits;
use crate::parameter::glsl_fields;
use crate::{FrameUniforms, Input, Parameter, ThemeUniforms, UniformBlock as _, Warp};

/// Ghostty's names for `iCurrentCursorStyle`.
const DEFINES: &str = "\
#define CURSORSTYLE_BLOCK 0
#define CURSORSTYLE_BLOCK_HOLLOW 1
#define CURSORSTYLE_BAR 2
#define CURSORSTYLE_UNDERLINE 3
#define CURSORSTYLE_LOCK 4
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Number,
    Punctuation,
    /// Spaces and comments, line ends included.
    Blank,
    /// The `#` that starts a directive.
    Hash,
    /// The end of a directive's last line.
    DirectiveEnd,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
    start: usize,
    /// Inside a preprocessor line.
    directive: bool,
}

/// Splits GLSL far enough to change names safely. Joined together, the tokens are the source.
fn tokens(source: &str) -> Vec<Token<'_>> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    let mut directive = false;
    let mut line_start = true;
    while at < bytes.len() {
        let rest = &source[at..];
        let (kind, length) = match bytes[at] {
            b'\n' if directive => (Kind::DirectiveEnd, 1),
            b'\\' if rest.starts_with("\\\n") => (Kind::Blank, 2),
            b'\\' if rest.starts_with("\\\r\n") => (Kind::Blank, 3),
            byte if byte.is_ascii_whitespace() => (Kind::Blank, 1),
            b'/' if rest.starts_with("//") => (Kind::Blank, rest.find('\n').unwrap_or(rest.len())),
            b'/' if rest.starts_with("/*") => {
                let end = rest[2..].find("*/").map_or(rest.len(), |end| end + 4);
                (Kind::Blank, end)
            }
            b'#' if line_start && !directive => (Kind::Hash, 1),
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
                (Kind::Word, rest.bytes().take_while(|b| word(b)).count())
            }
            byte if byte.is_ascii_digit() => {
                let part = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'.';
                (Kind::Number, rest.bytes().take_while(|b| part(b)).count())
            }
            _ => (
                Kind::Punctuation,
                rest.chars().next().map_or(1, char::len_utf8),
            ),
        };
        directive |= kind == Kind::Hash;
        out.push(Token {
            kind,
            text: &rest[..length],
            start: at,
            directive,
        });
        if kind == Kind::DirectiveEnd {
            directive = false;
        }
        line_start = match kind {
            Kind::DirectiveEnd => true,
            Kind::Blank => line_start || rest[..length].contains('\n'),
            _ => false,
        };
        at += length;
    }
    out
}

/// The text naga gets, and the way back to the author's.
pub struct Translation {
    pub text: String,
    /// Places in `text` and the places in the source they come from, both ascending. Between
    /// two of them the texts run alike.
    places: Vec<(usize, usize)>,
    source: Range<usize>,
}

impl Translation {
    /// The byte of the author's file that `at` in the text comes from, if it comes from there.
    pub fn source_place(&self, at: usize) -> Option<usize> {
        if !self.source.contains(&at) {
            return None;
        }
        let index = self.places.partition_point(|(text, _)| *text <= at);
        let (text, source) = self.places[index.checked_sub(1)?];
        let next = self.places.get(index).map_or(usize::MAX, |(_, next)| *next);
        Some((source + at - text).min(next))
    }
}

/// Prepares `source` for naga. A single file has the input's usual names only; `named` gives
/// every input its own name as well.
pub fn translate(
    source: &str,
    inputs: &[Input],
    named: bool,
    parameters: &[Parameter],
    warp: &Warp,
) -> Result<Translation, String> {
    let tokens = tokens(source);
    if !tokens.iter().any(|one| one.text == "mainImage") {
        return Err("there is no `void mainImage(out vec4 fragColor, in vec2 fragCoord)`".into());
    }
    let mut translation = Translation {
        text: prelude(inputs, named, parameters, warp),
        places: Vec::new(),
        source: 0..0,
    };
    let mut changes = changes(&tokens);
    let set_globals = set_globals(&tokens, &mut changes);
    for (name, test) in [("isnan", ">"), ("isinf", "==")] {
        if tokens.iter().any(|token| token.text == name) {
            for (value, answer) in [
                ("float", "bool"),
                ("vec2", "bvec2"),
                ("vec3", "bvec3"),
                ("vec4", "bvec4"),
            ] {
                let bits = "(floatBitsToUint(x) & 0x7fffffffu)";
                let test = match (answer, test) {
                    ("bool", _) => format!("{bits} {test} 0x7f800000u"),
                    (_, ">") => format!("greaterThan({bits}, u{value}(0x7f800000u))"),
                    _ => format!("equal({bits}, u{value}(0x7f800000u))"),
                };
                let _ = writeln!(
                    translation.text,
                    "{answer} fx_{name}({value} x) {{ return {test}; }}"
                );
            }
        }
    }
    let start = translation.text.len();
    for (index, token) in tokens.iter().enumerate() {
        let text = changes.get(&index).map_or(token.text, String::as_str);
        // Unchanged tokens after an unchanged token need no place of their own.
        if index == 0 || changes.contains_key(&index) || changes.contains_key(&(index - 1)) {
            translation
                .places
                .push((translation.text.len(), token.start));
        }
        translation.text.push_str(text);
    }
    translation.source = start..translation.text.len();
    let _ = write!(
        translation.text,
        "\nvoid main() {{\n{set_globals}mainImage(fx_color, gl_FragCoord.xy); }}\n"
    );
    Ok(translation)
}

fn prelude(inputs: &[Input], named: bool, parameters: &[Parameter], warp: &Warp) -> String {
    let (fields, defines) = glsl_fields(parameters);
    let mut text = format!(
        "#version 450 core\n\
         layout(set = 0, binding = {BINDING_FRAME}, std140) uniform FxFrame {{\n{}}};\n\
         layout(set = 0, binding = {BINDING_THEME}, std140) uniform FxTheme {{\n{}}};\n\
         layout(set = 0, binding = {BINDING_PARAMETERS}, std140) uniform FxParams {{\n{fields}}};\n",
        FrameUniforms::glsl_fields(),
        ThemeUniforms::glsl_fields(),
    );
    for (channel, texture) in
        (0..GLSL_CHANNELS.max(inputs.len())).zip((BINDING_FIRST_INPUT..).step_by(2))
    {
        let _ = writeln!(
            text,
            "layout(set = 0, binding = {texture}) uniform texture2D fx_texture{channel};\n\
             layout(set = 0, binding = {}) uniform sampler fx_sampler{channel};\n\
             #define iChannel{channel} sampler2D(fx_texture{channel}, fx_sampler{channel})",
            texture + 1
        );
        if let Some(input) = inputs.get(channel).filter(|_| named) {
            let _ = writeln!(text, "#define {} iChannel{channel}", input.name);
        }
    }
    text.push_str("layout(location = 0) out vec4 fx_color;\n");
    text.push_str(DEFINES);
    text.push_str(&defines);
    if !warp.is_none() {
        text.push_str(&warp.glsl());
    }
    text
}

/// New texts for tokens, by index.
fn changes(tokens: &[Token<'_>]) -> BTreeMap<usize, String> {
    let mut changes = BTreeMap::new();
    let solid: Vec<usize> = (0..tokens.len())
        .filter(|index| !matches!(tokens[*index].kind, Kind::Blank | Kind::DirectiveEnd))
        .collect();
    let text = |at: usize| solid.get(at).map_or("", |index| tokens[*index].text);
    for (at, index) in solid.iter().enumerate() {
        let token = tokens[*index];
        match token.text {
            "#" if token.kind == Kind::Hash
                && matches!(text(at + 1), "version" | "extension" | "pragma") =>
            {
                for (index, token) in tokens.iter().enumerate().skip(*index) {
                    if token.kind == Kind::DirectiveEnd || !token.directive {
                        break;
                    }
                    changes.insert(index, String::new());
                }
            }
            "texture2D" | "texture2DLod" | "texture2DLodEXT" | "texture2DGradEXT"
                if text(at + 1) == "(" =>
            {
                let name = match token.text {
                    "texture2D" => "texture",
                    "texture2DGradEXT" => "textureGrad",
                    _ => "textureLod",
                };
                changes.insert(*index, name.into());
            }
            "isnan" | "isinf" if text(at + 1) == "(" => {
                changes.insert(*index, format!("fx_{}", token.text));
            }
            "uniform" if !token.directive => {
                drop_known_uniform(tokens, &solid, at, &mut changes);
            }
            "sampler2D" if !token.directive && matches!(text(at + 2), "," | ")") => {
                let name = text(at + 1);
                if !name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_') {
                    continue;
                }
                changes.insert(*index, "texture2D".into());
                for at in body_after_parameters(at, &text) {
                    if text(at) == name && text(at - 1) != "." {
                        changes.insert(solid[at], format!("sampler2D({name}, fx_sampler0)"));
                    }
                }
            }
            _ => {}
        }
    }
    changes
}

/// Turns `T a = f();` outside of functions into `T a; void fx_set_0() { a = f(); }`. Gives what
/// calls these functions, under the same `#if`s as the variables are.
fn set_globals(tokens: &[Token<'_>], changes: &mut BTreeMap<usize, String>) -> String {
    let solid: Vec<usize> = (0..tokens.len())
        .filter(|index| tokens[*index].kind != Kind::Blank)
        .collect();
    let text = |at: usize| solid.get(at).map_or("", |index| tokens[*index].text);
    let mut calls = String::new();
    let mut count = 0;
    let mut depth = 0_usize;
    // Where the statement started.
    let mut start = 0;
    for (at, index) in solid.iter().enumerate() {
        let token = tokens[*index];
        if token.directive {
            if token.kind == Kind::Hash
                && matches!(
                    text(at + 1),
                    "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif"
                )
            {
                let line = tokens[*index..].iter();
                let line = line.take_while(|token| token.directive);
                calls.extend(line.map(|token| token.text));
                if !calls.ends_with('\n') {
                    calls.push('\n');
                }
            }
            start = at + 1;
            continue;
        }
        match token.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth = depth.saturating_sub(1);
                if depth == 0 && token.text == "}" {
                    start = at + 1;
                }
            }
            ";" if depth == 0 => {
                if !matches!(text(start), "const" | "uniform" | "layout" | "in" | "out") {
                    set_declared(tokens, &solid[start..=at], changes, &mut calls, &mut count);
                }
                start = at + 1;
            }
            _ => {}
        }
    }
    if count == 0 { String::new() } else { calls }
}

/// Does so for one `statement`, which may declare several variables.
fn set_declared(
    tokens: &[Token<'_>],
    statement: &[usize],
    changes: &mut BTreeMap<usize, String>,
    calls: &mut String,
    count: &mut usize,
) {
    let text = |at: usize| statement.get(at).map_or("", |index| tokens[*index].text);
    // Places of what separates variables and values.
    let mut depth = 0_usize;
    let mut marks = Vec::new();
    for at in 0..statement.len() {
        match text(at) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "=" | "," | ";" if depth == 0 => marks.push(at),
            _ => {}
        }
    }
    // The name before a mark, which may have a size after it.
    let name_before = |mark: usize| {
        let mut at = mark.checked_sub(1)?;
        if text(at) == "]" {
            at = (0..at).rev().find(|at| text(*at) == "[")?.checked_sub(1)?;
        }
        (at > 0 && tokens[statement[at]].kind == Kind::Word).then_some(at)
    };
    let Some(first) = marks.first().and_then(|mark| name_before(*mark)) else {
        return;
    };
    let kind: Vec<&str> = (0..first).map(text).collect();
    let is_plain = |at: usize| {
        const KINDS: [&str; 5] = ["float", "int", "uint", "bool", "double"];
        let word = text(at);
        tokens[statement[at]].kind != Kind::Word
            || matches!(word, "true" | "false")
            || KINDS.contains(&word)
            || ["vec", "ivec", "uvec", "bvec", "mat"].iter().any(|kind| {
                let size = word.strip_prefix(kind);
                size.is_some_and(|size| size.starts_with(|first: char| first.is_ascii_digit()))
            })
    };
    for pair in marks.windows(2) {
        let [equals, end] = [pair[0], pair[1]];
        // Without a size, the value gives it.
        if text(equals) != "=" || text(equals - 1) == "]" && text(equals - 2) == "[" {
            continue;
        }
        let Some(name) = name_before(equals) else {
            continue;
        };
        if (equals + 1..end).all(is_plain) {
            continue;
        }
        let set = format!("; void fx_set_{count}() {{ {} =", text(name));
        changes.insert(statement[equals], set);
        let after = if text(end) == "," {
            format!("; }} {}", kind.join(" "))
        } else {
            "; }".into()
        };
        changes.insert(statement[end], after);
        let _ = writeln!(calls, "fx_set_{count}();");
        *count += 1;
    }
}

/// The solid tokens of the body whose parameter list holds token `at`; none for a prototype.
fn body_after_parameters<'a>(at: usize, text: &impl Fn(usize) -> &'a str) -> Range<usize> {
    let close = |mut at: usize, open: &str, shut: &str, mut depth: usize| loop {
        match text(at) {
            "" => return at,
            one if one == open => depth += 1,
            one if one == shut => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
        at += 1;
    };
    let start = close(at, "(", ")", 1) + 1;
    if text(start) == "{" {
        start + 1..close(start, "{", "}", 0)
    } else {
        0..0
    }
}

/// `uniform float iTime;` and the like, for shaders that also run elsewhere.
fn drop_known_uniform(
    tokens: &[Token<'_>],
    solid: &[usize],
    at: usize,
    changes: &mut BTreeMap<usize, String>,
) {
    let statement: Vec<usize> = solid[at..]
        .iter()
        .copied()
        .take_while(|index| tokens[*index].text != ";")
        .collect();
    let known = |name: &str| {
        name.starts_with("iChannel")
            || FrameUniforms::FIELDS
                .iter()
                .chain(ThemeUniforms::FIELDS)
                .any(|field| field.glsl == name)
    };
    // `uniform`, maybe a precision, the type, the name, maybe `[4]`.
    if statement.len() <= 8 && statement.iter().any(|index| known(tokens[*index].text)) {
        for index in &statement {
            changes.insert(*index, String::new());
        }
        if let Some(semicolon) = solid.get(at + statement.len()) {
            changes.insert(*semicolon, String::new());
        }
    }
}

/// naga marks every `switch` case without a `break` at its end as running into the next one, a
/// case that returns too. WGSL has no such cases; the ones that end anyway need none.
pub fn close_switch_cases(module: &mut naga::Module) {
    for (_, function) in module.functions.iter_mut() {
        close_cases(&mut function.body);
    }
    for entry in &mut module.entry_points {
        close_cases(&mut entry.function.body);
    }
}

fn close_cases(block: &mut naga::Block) {
    use naga::Statement;
    for statement in block.iter_mut() {
        match statement {
            Statement::Block(block) => close_cases(block),
            Statement::If { accept, reject, .. } => {
                close_cases(accept);
                close_cases(reject);
            }
            Statement::Loop {
                body, continuing, ..
            } => {
                close_cases(body);
                close_cases(continuing);
            }
            Statement::Switch { cases, .. } => {
                for case in cases {
                    close_cases(&mut case.body);
                    case.fall_through &= !ends(&case.body);
                }
            }
            _ => {}
        }
    }
}

/// Whether nothing after `block` runs.
fn ends(block: &naga::Block) -> bool {
    use naga::Statement;
    match block.last() {
        Some(Statement::Block(block)) => ends(block),
        Some(Statement::If { accept, reject, .. }) => ends(accept) && ends(reject),
        Some(
            Statement::Return { .. } | Statement::Break | Statement::Continue | Statement::Kill,
        ) => true,
        _ => false,
    }
}

/// Refuses sources that would make naga's preprocessor or parser use memory or stack without
/// bound: macros that grow exponentially, and very deep nesting. Gives the byte and the reason.
pub fn check_growth(source: &str, limits: &Limits) -> Result<(), (usize, String)> {
    let tokens = tokens(source);
    let solid: Vec<Token<'_>> = tokens
        .iter()
        .copied()
        .filter(|token| token.kind != Kind::Blank)
        .collect();
    check_nesting(&solid, limits)?;
    let too_long = |start: usize| {
        (
            start,
            format!(
                "its macros expand to more than {} tokens",
                limits.expanded_tokens
            ),
        )
    };
    let mut macros: BTreeMap<&str, Macro> = BTreeMap::new();
    let mut total: u64 = 0;
    let mut at = 0;
    while at < solid.len() {
        let token = solid[at];
        let end = if token.kind == Kind::Hash {
            at + solid[at..]
                .iter()
                .take_while(|token| token.kind != Kind::DirectiveEnd)
                .count()
        } else {
            at + solid[at..]
                .iter()
                .take_while(|token| token.kind != Kind::Hash)
                .count()
        };
        let part = &solid[at..end];
        if token.kind == Kind::Hash && part.get(1).is_some_and(|one| one.text == "define") {
            if let Some(name) = part.get(2) {
                // `#define F(a)` takes arguments only without a space before the bracket.
                let arguments = part.get(3).is_some_and(|open| {
                    open.text == "(" && open.start == name.start + name.text.len()
                });
                let body = if arguments {
                    let close = part.iter().position(|one| one.text == ")");
                    close.map_or(3, |close| close + 1)
                } else {
                    3
                };
                let names: BTreeSet<&str> = part[3..body.min(part.len())]
                    .iter()
                    .filter(|one| one.kind == Kind::Word)
                    .map(|one| one.text)
                    .collect();
                let one = Macro {
                    size: expanded(&part[body.min(part.len())..], &macros),
                    copies: names
                        .iter()
                        .map(|name| part[body..].iter().filter(|one| one.text == *name).count())
                        .max()
                        .unwrap_or(1)
                        .max(1) as u64,
                };
                if one.size > limits.expanded_tokens {
                    return Err(too_long(token.start));
                }
                // Defined twice, in two branches of an `#if`: the larger counts.
                let known = macros.entry(name.text).or_insert(one);
                known.size = known.size.max(one.size);
                known.copies = known.copies.max(one.copies);
            }
        } else {
            total = total.saturating_add(expanded(part, &macros));
            if total > limits.expanded_tokens {
                return Err(too_long(token.start));
            }
        }
        at = end.max(at + 1);
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Macro {
    /// Tokens of the body with everything in it expanded.
    size: u64,
    /// How often the body repeats its most used argument.
    copies: u64,
}

/// An upper bound of the tokens `part` expands to.
fn expanded(part: &[Token<'_>], macros: &BTreeMap<&str, Macro>) -> u64 {
    let mut total: u64 = 0;
    // How often what is inside each open bracket is repeated.
    let mut factors: Vec<u64> = vec![1];
    let mut called: Option<u64> = None;
    for token in part {
        let factor = factors.last().copied().unwrap_or(1);
        let one = macros.get(token.text);
        total = total.saturating_add(factor.saturating_mul(1 + one.map_or(0, |one| one.size)));
        match token.text {
            "(" => factors.push(factor.saturating_mul(called.unwrap_or(1))),
            ")" if factors.len() > 1 => {
                factors.pop();
            }
            _ => {}
        }
        called = one.map(|one| one.copies);
    }
    total
}

fn check_nesting(solid: &[Token<'_>], limits: &Limits) -> Result<(), (usize, String)> {
    /// Operators in one statement. naga's trees of them are as deep as there are operators.
    const OPERATORS: usize = 2000;
    let mut depth: usize = 0;
    let mut operators = 0;
    let mut branches = 0;
    let mut prefixes = 0;
    for token in solid {
        match token.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "else" => branches += 1,
            _ => {}
        }
        if matches!(token.text, ";" | "{" | "}") {
            operators = 0;
        } else {
            operators += 1;
        }
        // A run of signs, or of `? :` and `=`, nests without brackets.
        if matches!(token.text, "-" | "+" | "!" | "~" | "?" | "=") {
            prefixes += 1;
        } else if matches!(token.text, ";" | "{" | "}" | ",") {
            prefixes = 0;
        }
        if depth > limits.nesting
            || operators > OPERATORS
            || prefixes > 8 * limits.nesting
            || branches > 8 * limits.nesting
        {
            return Err((token.start, "this nests too deeply".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "void mainImage(out vec4 c, in vec2 p) { c = vec4(1.0); }";

    fn text(source: &str) -> String {
        let translation = translate(source, &[], false, &[], &Warp::default())
            .ok()
            .unwrap();
        translation.text[translation.source].to_owned()
    }

    #[test]
    fn only_what_naga_cannot_read_changes() {
        assert_eq!(text(BODY), BODY);
        assert_eq!(
            text(&format!("#version 300 es\nuniform float iTime;\n{BODY}")),
            format!("\n  \n{BODY}")
        );
        assert_eq!(
            text(&format!(
                "vec4 at(sampler2D map, vec2 p) {{ return texture2D(map, p.map); }}\n{BODY}"
            )),
            format!(
                "vec4 at(texture2D map, vec2 p) {{ return texture(sampler2D(map, fx_sampler0), p.map); }}\n{BODY}"
            )
        );
    }

    #[test]
    fn globals_are_set_before_the_shader_runs() {
        let source = format!(
            "vec2 plain = vec2(-1.0, 2.0);\nconst float C = 2.0 * 3.0;\n#ifdef WEB\n\
             float a = f(1.0, 2.0), b, c[2] = float[2](C, b);\n#else // not\n\
             vec4 d = iDate;\n#endif\nfloat f(float x) {{ float y = f(x); return y; }}\n{BODY}"
        );
        let translation = translate(&source, &[], false, &[], &Warp::default())
            .ok()
            .unwrap();
        assert_eq!(
            text(&source),
            format!(
                "vec2 plain = vec2(-1.0, 2.0);\nconst float C = 2.0 * 3.0;\n#ifdef WEB\n\
                 float a ; void fx_set_0() {{ a = f(1.0, 2.0); }} float b, c[2] ; \
                 void fx_set_1() {{ c = float[2](C, b); }}\n#else // not\n\
                 vec4 d ; void fx_set_2() {{ d = iDate; }}\n#endif\n\
                 float f(float x) {{ float y = f(x); return y; }}\n{BODY}"
            )
        );
        assert!(translation.text.ends_with(
            "void main() {\n#ifdef WEB\nfx_set_0();\nfx_set_1();\n#else // not\nfx_set_2();\n\
             #endif\nmainImage(fx_color, gl_FragCoord.xy); }\n"
        ));
    }

    #[test]
    fn places_lead_back_to_the_source() {
        let source = format!("#version 100\nvec4 a = texture2D(iChannel0, bad);\n{BODY}");
        let translation = translate(&source, &[], false, &[], &Warp::default())
            .ok()
            .unwrap();
        for word in ["vec4 a", "iChannel0, bad", "bad", "void mainImage"] {
            let at = translation.source.start
                + translation.text[translation.source.clone()]
                    .find(word)
                    .unwrap();
            assert_eq!(translation.source_place(at), source.find(word), "{word}");
        }
        assert_eq!(translation.source_place(0), None);
        assert_eq!(translation.source_place(translation.text.len() - 2), None);
    }

    #[test]
    fn growth_is_refused_before_it_happens() {
        let limits = Limits::default();
        let mut bomb = String::from("#define A0 x x x x\n");
        for level in 1..40 {
            let _ = writeln!(bomb, "#define A{level} A{0} A{0}", level - 1);
        }
        assert!(check_growth(&bomb, &limits).is_err());
        let calls = format!(
            "#define T(a) a a\nfloat x = {}1{};",
            "T(".repeat(30),
            ")".repeat(30)
        );
        assert!(check_growth(&calls, &limits).is_err());
        assert!(check_growth(&"(".repeat(100), &limits).is_err());
        assert!(check_growth(&format!("x = {}1;", "-".repeat(5000)), &limits).is_err());
        assert!(
            check_growth(
                "#define R(a) mat2(cos(a), sin(a), -sin(a), cos(a))\nmat2 m = R(1.0);",
                &limits
            )
            .is_ok()
        );
        assert!(check_growth("#define", &limits).is_ok());
        assert!(check_growth("#define F(a", &limits).is_ok());
    }

    #[test]
    fn a_file_without_an_effect_says_so() {
        let error = translate("void main() {}", &[], false, &[], &Warp::default());
        assert!(error.is_err_and(|error| error.contains("mainImage")));
    }
}
