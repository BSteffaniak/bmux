//! The `JSON` object.

use super::arg;
use super::object::is_array_value;
use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let j = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("JSON");
    rt.define_value(g, k, Value::Object(j), WRITABLE | CONFIGURABLE);
    rt.define_method(j, "parse", 2, parse);
    rt.define_method(j, "stringify", 3, stringify);
    let string_value = Value::string_in("JSON", &mut rt.heap);
    rt.define_value(j, symbols::TO_STRING_TAG.into(), string_value, CONFIGURABLE);
}

struct Parser<'a> {
    s: &'a [u16],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while let Some(&c) = self.s.get(self.i) {
            if c == 0x20 || c == 0x09 || c == 0x0A || c == 0x0D {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(u16::from(c)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn lit(&mut self, word: &str) -> bool {
        let w: Vec<u16> = word.encode_utf16().collect();
        if self.s[self.i..].starts_with(&w) {
            self.i += w.len();
            true
        } else {
            false
        }
    }

    fn string(&mut self) -> Result<Vec<u16>, String> {
        let mut out = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return Err("unterminated string".into());
            };
            self.i += 1;
            match c {
                0x22 => return Ok(out),
                0x5C => {
                    let Some(e) = self.peek() else {
                        return Err("bad escape".into());
                    };
                    self.i += 1;
                    let ch = match u8::try_from(e).unwrap_or(0) {
                        b'"' => 0x22,
                        b'\\' => 0x5C,
                        b'/' => 0x2F,
                        b'b' => 0x08,
                        b'f' => 0x0C,
                        b'n' => 0x0A,
                        b'r' => 0x0D,
                        b't' => 0x09,
                        b'u' => {
                            let mut v = 0u16;
                            for _ in 0..4 {
                                let d = self
                                    .peek()
                                    .and_then(|c| char::from_u32(u32::from(c)))
                                    .and_then(|c| c.to_digit(16))
                                    .ok_or("bad unicode escape")?;
                                self.i += 1;
                                v = v * 16 + u16::try_from(d).unwrap_or(0);
                            }
                            v
                        }
                        _ => return Err("bad escape".into()),
                    };
                    out.push(ch);
                }
                c if c < 0x20 => return Err("control character in string".into()),
                c => out.push(c),
            }
        }
    }

    fn number(&mut self) -> Result<f64, String> {
        let start = self.i;
        self.eat(b'-');
        match self.peek() {
            Some(0x30) => self.i += 1,
            Some(c) if (0x31..=0x39).contains(&c) => {
                while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                    self.i += 1;
                }
            }
            _ => return Err("bad number".into()),
        }
        if self.eat(b'.') {
            let d = self.i;
            while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                self.i += 1;
            }
            if self.i == d {
                return Err("bad number".into());
            }
        }
        if self.peek() == Some(0x65) || self.peek() == Some(0x45) {
            self.i += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            let d = self.i;
            while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                self.i += 1;
            }
            if self.i == d {
                return Err("bad number".into());
            }
        }
        let text = String::from_utf16_lossy(&self.s[start..self.i]);
        Ok(text.strip_prefix('-').map_or_else(
            || crate::number::parse_decimal(&text),
            |rest| -crate::number::parse_decimal(rest),
        ))
    }

    fn value(&mut self, rt: &mut Runtime, depth: u32) -> Result<Value, String> {
        if depth > 5000 {
            return Err("nesting too deep".into());
        }
        self.ws();
        let Some(c) = self.peek() else {
            return Err("unexpected end of JSON input".into());
        };
        match u8::try_from(c).unwrap_or(0) {
            b'{' => {
                self.i += 1;
                let o = rt.new_object();
                self.ws();
                if self.eat(b'}') {
                    return Ok(Value::Object(o));
                }
                loop {
                    self.ws();
                    if !self.eat(b'"') {
                        return Err("expected property name".into());
                    }
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(b':') {
                        return Err("expected ':'".into());
                    }
                    let v = self.value(rt, depth + 1)?;
                    let key = rt.atoms.key_units(&k);
                    rt.define_value(o, key, v, crate::shape::WEC);
                    self.ws();
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b'}') {
                        return Ok(Value::Object(o));
                    }
                    return Err("expected ',' or '}'".into());
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b']') {
                    return Ok(Value::Object(rt.new_array(items)));
                }
                loop {
                    items.push(self.value(rt, depth + 1)?);
                    self.ws();
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b']') {
                        return Ok(Value::Object(rt.new_array(items)));
                    }
                    return Err("expected ',' or ']'".into());
                }
            }
            b'"' => {
                self.i += 1;
                let units = self.string()?;
                Ok(Value::String(JsStr::from_units(units, &mut rt.heap)))
            }
            b't' if self.lit("true") => Ok(Value::Bool(true)),
            b'f' if self.lit("false") => Ok(Value::Bool(false)),
            b'n' if self.lit("null") => Ok(Value::Null),
            b'-' | b'0'..=b'9' => Ok(Value::Number(self.number()?)),
            _ => Err("unexpected token in JSON".into()),
        }
    }
}

fn parse(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let text = rt.to_string(&arg(args, 0))?;
    let units = text.units(&rt.heap).to_vec();
    let mut p = Parser { s: &units, i: 0 };
    let v = match p.value(rt, 0) {
        Ok(v) => v,
        Err(m) => return rt.syntax_error(&format!("JSON.parse: {m}")),
    };
    p.ws();
    if p.i != p.s.len() {
        return rt.syntax_error("JSON.parse: unexpected non-whitespace character after JSON data");
    }
    let reviver = arg(args, 1);
    if rt.is_callable(&reviver) {
        let root = rt.new_object();
        rt.create_data_property_or_throw(root, names::EMPTY.into(), v)?;
        return internalize(rt, root, names::EMPTY.into(), &reviver);
    }
    Ok(v)
}

fn internalize(rt: &mut Runtime, holder: Gc, key: PropertyKey, reviver: &Value) -> JsResult<Value> {
    let val = rt.get(holder, key)?;
    if let Value::Object(o) = val {
        if is_array_value(rt, &val)? {
            let len = rt.length_of_array_like(o)?;
            for i in 0..len {
                let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
                let nv = internalize(rt, o, k, reviver)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
            }
        } else {
            // EnumerableOwnProperties: the key list is fixed before any reviver call.
            let mut keys = Vec::new();
            for k in rt.own_property_keys(o)? {
                if !rt.key_is_symbol(k)
                    && rt
                        .get_own_property(o, k)?
                        .is_some_and(|d| d.enumerable == Some(true))
                {
                    keys.push(k);
                }
            }
            for k in keys {
                let nv = internalize(rt, o, k, reviver)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
            }
        }
    }
    let kv = rt.key_to_value(key);
    rt.call(reviver, &Value::Object(holder), &[kv, val])
}

struct Stringifier {
    replacer: Option<Value>,
    allow: Option<Vec<PropertyKey>>,
    gap: Vec<u16>,
    indent: Vec<u16>,
    stack: Vec<Gc>,
}

/// `QuoteJSONString`.
pub fn quote(s: JsStr, out: &mut Vec<u16>, heap: &crate::heap::Heap) {
    out.push(0x22);
    let u = s.units(heap);
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        match c {
            0x08 => out.extend("\\b".encode_utf16()),
            0x09 => out.extend("\\t".encode_utf16()),
            0x0A => out.extend("\\n".encode_utf16()),
            0x0C => out.extend("\\f".encode_utf16()),
            0x0D => out.extend("\\r".encode_utf16()),
            0x22 => out.extend("\\\"".encode_utf16()),
            0x5C => out.extend("\\\\".encode_utf16()),
            c if c < 0x20 => out.extend(format!("\\u{c:04x}").encode_utf16()),
            0xD800..=0xDBFF if u.get(i + 1).is_some_and(|n| (0xDC00..=0xDFFF).contains(n)) => {
                out.push(c);
                out.push(u[i + 1]);
                i += 1;
            }
            0xD800..=0xDFFF => out.extend(format!("\\u{c:04x}").encode_utf16()),
            c => out.push(c),
        }
        i += 1;
    }
    out.push(0x22);
}

impl Stringifier {
    fn property(
        &mut self,
        rt: &mut Runtime,
        holder: Gc,
        key: PropertyKey,
        out: &mut Vec<u16>,
    ) -> JsResult<bool> {
        let mut v = rt.get(holder, key)?;
        if matches!(v, Value::Object(_) | Value::BigInt(_)) {
            let f = rt.get_v(&v, names::TO_JSON.into())?;
            if rt.is_callable(&f) {
                let kv = rt.key_to_value(key);
                v = rt.call(&f, &v, &[kv])?;
            }
        }
        if let Some(r) = &self.replacer {
            let kv = rt.key_to_value(key);
            v = rt.call(r, &Value::Object(holder), &[kv, v])?;
        }
        if let Value::Object(g) = v {
            match &rt.heap.obj(g).kind {
                ObjectKind::Number(_) => v = Value::Number(rt.to_number(&v)?),
                ObjectKind::String(_) => v = Value::String(rt.to_string(&v)?),
                ObjectKind::Boolean(b) => v = Value::Bool(*b),
                ObjectKind::BigInt(b) => v = Value::BigInt(*b),
                _ => {}
            }
        }
        match &v {
            Value::Null => out.extend("null".encode_utf16()),
            Value::Bool(b) => out.extend(if *b { "true" } else { "false" }.encode_utf16()),
            Value::String(s) => quote(*s, out, &rt.heap),
            Value::Number(n) => {
                if n.is_finite() {
                    out.extend(crate::number::number_to_string(*n).encode_utf16());
                } else {
                    out.extend("null".encode_utf16());
                }
            }
            Value::BigInt(_) => return rt.type_error("Do not know how to serialize a BigInt"),
            Value::Object(g) if !rt.is_callable(&v) => {
                if is_array_value(rt, &v)? {
                    self.array(rt, *g, out)?;
                } else {
                    self.object(rt, *g, out)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn enter(&mut self, rt: &mut Runtime, g: Gc) -> JsResult<()> {
        if self.stack.contains(&g) {
            return rt.type_error("Converting circular structure to JSON");
        }
        if self.stack.len() > 5000 {
            return rt.range_error("Maximum call stack size exceeded");
        }
        self.stack.push(g);
        Ok(())
    }

    fn object(&mut self, rt: &mut Runtime, g: Gc, out: &mut Vec<u16>) -> JsResult<()> {
        self.enter(rt, g)?;
        let stepback = self.indent.clone();
        self.indent.extend_from_slice(&self.gap.clone());
        let keys = if let Some(a) = &self.allow {
            a.clone()
        } else {
            let mut ks = Vec::new();
            for k in rt.own_property_keys(g)? {
                if rt.key_is_symbol(k) {
                    continue;
                }
                if rt
                    .get_own_property(g, k)?
                    .is_some_and(|d| d.enumerable == Some(true))
                {
                    ks.push(k);
                }
            }
            ks
        };
        out.push(u16::from(b'{'));
        let mut any = false;
        for k in keys {
            let mut item = Vec::new();
            let kv = rt.key_to_value(k);
            let Value::String(ks) = kv else { continue };
            quote(ks, &mut item, &rt.heap);
            item.push(u16::from(b':'));
            if !self.gap.is_empty() {
                item.push(u16::from(b' '));
            }
            if !self.property(rt, g, k, &mut item)? {
                continue;
            }
            if any {
                out.push(u16::from(b','));
            }
            if !self.gap.is_empty() {
                out.push(0x0A);
                out.extend_from_slice(&self.indent);
            }
            out.extend_from_slice(&item);
            any = true;
        }
        if any && !self.gap.is_empty() {
            out.push(0x0A);
            out.extend_from_slice(&stepback);
        }
        out.push(u16::from(b'}'));
        self.stack.pop();
        self.indent = stepback;
        Ok(())
    }

    fn array(&mut self, rt: &mut Runtime, g: Gc, out: &mut Vec<u16>) -> JsResult<()> {
        self.enter(rt, g)?;
        let stepback = self.indent.clone();
        self.indent.extend_from_slice(&self.gap.clone());
        let len = rt.length_of_array_like(g)?;
        out.push(u16::from(b'['));
        for i in 0..len {
            if i > 0 {
                out.push(u16::from(b','));
            }
            if !self.gap.is_empty() {
                out.push(0x0A);
                out.extend_from_slice(&self.indent);
            }
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            if !self.property(rt, g, k, out)? {
                out.extend("null".encode_utf16());
            }
        }
        if len > 0 && !self.gap.is_empty() {
            out.push(0x0A);
            out.extend_from_slice(&stepback);
        }
        out.push(u16::from(b']'));
        self.stack.pop();
        self.indent = stepback;
        Ok(())
    }
}

fn stringify(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let value = arg(args, 0);
    let replacer = arg(args, 1);
    let mut space = arg(args, 2);
    let mut st = Stringifier {
        replacer: None,
        allow: None,
        gap: Vec::new(),
        indent: Vec::new(),
        stack: Vec::new(),
    };
    if rt.is_callable(&replacer) {
        st.replacer = Some(replacer.clone());
    } else if is_array_value(rt, &replacer)? {
        let Value::Object(r) = replacer else {
            unreachable!()
        };
        let len = rt.length_of_array_like(r)?;
        let mut list: Vec<PropertyKey> = Vec::new();
        for i in 0..len {
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            let v = rt.get(r, k)?;
            let item = match &v {
                Value::String(_) | Value::Number(_) => Some(rt.to_string(&v)?),
                Value::Object(g)
                    if matches!(
                        rt.heap.obj(*g).kind,
                        ObjectKind::String(_) | ObjectKind::Number(_)
                    ) =>
                {
                    Some(rt.to_string(&v)?)
                }
                _ => None,
            };
            if let Some(s) = item {
                let k = rt.key_js(s);
                if !list.contains(&k) {
                    list.push(k);
                }
            }
        }
        st.allow = Some(list);
    }
    if let Value::Object(g) = space {
        match &rt.heap.obj(g).kind {
            ObjectKind::Number(_) => space = Value::Number(rt.to_number(&space)?),
            ObjectKind::String(_) => space = Value::String(rt.to_string(&space)?),
            _ => {}
        }
    }
    match &space {
        Value::Number(n) => {
            let n = crate::number::to_integer_or_infinity(*n).clamp(0.0, 10.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                st.gap = vec![u16::from(b' '); n as usize];
            }
        }
        Value::String(s) => st.gap = s.units(&rt.heap)[..s.len(&rt.heap).min(10)].to_vec(),
        _ => {}
    }
    let wrapper = rt.new_object();
    rt.create_data_property_or_throw(wrapper, names::EMPTY.into(), value)?;
    let mut out = Vec::new();
    if st.property(rt, wrapper, names::EMPTY.into(), &mut out)? {
        Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
    } else {
        Ok(Value::Undefined)
    }
}
