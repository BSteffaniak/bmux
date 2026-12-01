//! Fixture records from the TOML crates BMUX used before (toml 1.2.2, toml_edit 0.25.20),
//! mirroring `packages/toml/tests/shared/engine_bmux.rs` call for call.

use std::fmt::Write as _;

use toml::{Table as TomlTable, Value};
use toml_edit::{DocumentMut, Item, Table, Value as EditValue, value};

use crate::edits::{Edit, Padding};
use crate::records::{Records, escape};

pub fn dump(value: &Value, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    match value {
        Value::String(text) => {
            let _ = writeln!(out, "{pad}string \"{}\"", escape(text));
        }
        Value::Integer(number) => {
            let _ = writeln!(out, "{pad}integer {number}");
        }
        Value::Float(number) => {
            let _ = writeln!(out, "{pad}float {:016x}", number.to_bits());
        }
        Value::Boolean(flag) => {
            let _ = writeln!(out, "{pad}boolean {flag}");
        }
        Value::Datetime(datetime) => {
            let _ = writeln!(out, "{pad}datetime {datetime}");
        }
        Value::Array(items) => {
            let _ = writeln!(out, "{pad}array {}", items.len());
            for item in items {
                dump(item, indent + 1, out);
            }
        }
        Value::Table(table) => {
            let _ = writeln!(out, "{pad}table {}", table.len());
            for (key, item) in table {
                let _ = writeln!(out, "{pad}key \"{}\"", escape(key));
                dump(item, indent + 1, out);
            }
        }
    }
}

fn dumped(value: &Value) -> String {
    let mut out = String::new();
    dump(value, 0, &mut out);
    out
}

pub fn text_records(input: &str, records: &mut Records) {
    let parsed = toml::from_str::<Value>(input);
    records.section(
        "parse",
        &match &parsed {
            Ok(value) => format!("ok\n{}", dumped(value)),
            Err(error) => format!("err\n{error}"),
        },
    );
    records.section(
        "document",
        &match input.parse::<DocumentMut>() {
            Ok(document) => format!("ok\n{document}"),
            Err(error) => format!("err\n{error}"),
        },
    );
    if let Ok(value) = parsed {
        let written = |result: Result<String, toml::ser::Error>| match result {
            Ok(text) => format!("ok\n{text}"),
            Err(error) => format!("err\n{error}"),
        };
        records.section("to_string", &written(toml::to_string(&value)));
        records.section("to_string_pretty", &written(toml::to_string_pretty(&value)));
        records.section("inline", &value.to_string());
    }
}

fn parse_cli_value(raw: &str) -> EditValue {
    if raw.eq_ignore_ascii_case("true") {
        return toml_edit::value(true).into_value().unwrap();
    }
    if raw.eq_ignore_ascii_case("false") {
        return toml_edit::value(false).into_value().unwrap();
    }
    if let Ok(integer) = raw.parse::<i64>() {
        return toml_edit::value(integer).into_value().unwrap();
    }
    if let Ok(float) = raw.parse::<f64>()
        && raw.contains('.')
    {
        return toml_edit::value(float).into_value().unwrap();
    }
    toml_edit::value(raw).into_value().unwrap()
}

fn set_dotted_key(document: &mut DocumentMut, key: &str, new_value: EditValue) -> Result<(), String> {
    let segments: Vec<&str> = key.split('.').collect();
    let mut table = document.as_table_mut();
    for &segment in &segments[..segments.len() - 1] {
        if !table.contains_key(segment) {
            table.insert(segment, Item::Table(Table::new()));
        }
        match table.get_mut(segment) {
            Some(Item::Table(child)) => table = child,
            Some(_) => {
                return Err(format!(
                    "cannot traverse into non-table key '{segment}' while setting '{key}'"
                ));
            }
            None => unreachable!(),
        }
    }
    let leaf = segments[segments.len() - 1];
    table[leaf] = Item::Value(new_value);
    Ok(())
}

fn set_padding(source: &str, spec: &Padding) -> Result<DocumentMut, String> {
    let mut document = if source.trim().is_empty() {
        DocumentMut::new()
    } else {
        source
            .parse::<DocumentMut>()
            .map_err(|error| format!("cannot parse bmux.toml: {error}"))?
    };
    let padding = &mut document["plugins"]["settings"]["bmux.pane_runtime"]["padding"];
    padding["left"] = value(i64::from(spec.left));
    padding["right"] = value(i64::from(spec.right));
    padding["top"] = value(i64::from(spec.top));
    padding["bottom"] = value(i64::from(spec.bottom));
    if let Some(width) = spec.max_content_width {
        padding["max_content_width"] = value(i64::from(width));
    } else {
        padding
            .as_table_like_mut()
            .map(|table| table.remove("max_content_width"));
    }
    if let Some(height) = spec.max_content_height {
        padding["max_content_height"] = value(i64::from(height));
    } else {
        padding
            .as_table_like_mut()
            .map(|table| table.remove("max_content_height"));
    }
    padding["horizontal_alignment"] = value(spec.horizontal_alignment);
    padding["vertical_alignment"] = value(spec.vertical_alignment);
    Ok(document)
}

pub fn edit_output(source: &str, edit: &Edit) -> String {
    let outcome = std::panic::catch_unwind(|| match edit {
        Edit::Set(key, raw) => match source.parse::<DocumentMut>() {
            Ok(mut document) => match set_dotted_key(&mut document, key, parse_cli_value(raw)) {
                Ok(()) => format!("ok\n{document}"),
                Err(error) => format!("err\n{error}"),
            },
            Err(error) => format!("parse error\n{error}"),
        },
        Edit::ActiveProfile(profile) => match source.parse::<DocumentMut>() {
            Ok(mut document) => match set_dotted_key(
                &mut document,
                "composition.active_profile",
                toml_edit::value(*profile).into_value().expect("string value"),
            ) {
                Ok(()) => format!("ok\n{document}"),
                Err(error) => format!("err\n{error}"),
            },
            Err(error) => format!("parse error\n{error}"),
        },
        Edit::Padding(spec) => match set_padding(source, spec) {
            Ok(document) => format!("ok\n{document}"),
            Err(error) => format!("err\n{error}"),
        },
    });
    outcome.unwrap_or_else(|_| "panic".to_owned())
}

fn debug_result<T: std::fmt::Debug>(result: Result<T, toml::de::Error>) -> String {
    match result {
        Ok(value) => format!("ok {value:?}"),
        Err(error) => format!("err {error}"),
    }
}

pub fn typed_records(records: &mut Records) {
    use crate::typed::{
        Binding, Config, ESCAPES, EmptyTables, Flattened, FloatKeyMap, Floatkey, Floats, General,
        MapKeys, Mixed, MixedArray, MixedItem, Mode, Nested, NestedOptions, Newtype, Numbers,
        Owner, Plugin, Renamed, Shape, Shapes, Strict, Tagged, Unrepresentable, Untagged,
        ValueAfterTable, VecOfVecTables, WithHashMap, WithNewtype, WithTagged, WithUntagged,
    };
    use std::collections::{BTreeMap, HashMap};
    macro_rules! de {
        ($name:expr, $ty:ty, $text:expr) => {{
            records.case($name);
            records.section("from_str", &debug_result(toml::from_str::<$ty>($text)));
            let from_value = match toml::from_str::<Value>($text) {
                Ok(value) => debug_result(value.try_into::<$ty>()),
                Err(_) => "no value".to_owned(),
            };
            records.section("from_value", &from_value);
        }};
    }
    macro_rules! ser {
        ($name:expr, $value:expr) => {{
            let value = $value;
            records.case($name);
            let written = |result: Result<String, toml::ser::Error>| match result {
                Ok(text) => format!("ok\n{text}"),
                Err(error) => format!("err\n{error}\n{error:?}"),
            };
            records.section("to_string", &written(toml::to_string(&value)));
            records.section("to_string_pretty", &written(toml::to_string_pretty(&value)));
            let converted = Value::try_from(&value);
            records.section(
                "to_value",
                &match &converted {
                    Ok(converted) => format!("ok\n{}", dumped(converted)),
                    Err(error) => format!("err\n{error}"),
                },
            );
            if let Ok(converted) = converted {
                records.section("value_inline", &converted.to_string());
            }
        }};
    }
    deserialize_cases!(de, Value, TomlTable);
    serialize_cases!(ser);
}
