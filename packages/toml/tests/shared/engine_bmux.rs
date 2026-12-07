// Produces fixture records with bmux_toml. Shared by `tests/fixtures.rs` (which compares them
// with the committed records) and the generator's differential mode.

use std::fmt::Write as _;

use bmux_toml::edit::{Document, Item, Table, Value as EditValue, value};
use bmux_toml::{Table as TomlTable, Value};

use super::edits::{Edit, Padding};
use super::records::{Records, escape};

/// Writes a value as one line per scalar, for comparing parse results.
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

/// Parse, document round trip and serialization records for one input.
pub fn text_records(input: &str, records: &mut Records) {
    let parsed = bmux_toml::from_str::<Value>(input);
    records.section(
        "parse",
        &match &parsed {
            Ok(value) => format!("ok\n{}", dumped(value)),
            Err(error) => format!("err\n{error}"),
        },
    );
    records.section(
        "document",
        &match input.parse::<Document>() {
            Ok(document) => format!("ok\n{document}"),
            Err(error) => format!("err\n{error}"),
        },
    );
    if let Ok(value) = parsed {
        let written = |result: Result<String, bmux_toml::SerializeError>| match result {
            Ok(text) => format!("ok\n{text}"),
            Err(error) => format!("err\n{error}"),
        };
        records.section("to_string", &written(bmux_toml::to_string(&value)));
        records.section(
            "to_string_pretty",
            &written(bmux_toml::to_string_pretty(&value)),
        );
        records.section("inline", &value.to_string());
    }
}

fn parse_cli_value(raw: &str) -> EditValue {
    if raw.eq_ignore_ascii_case("true") {
        return EditValue::from(true);
    }
    if raw.eq_ignore_ascii_case("false") {
        return EditValue::from(false);
    }
    if let Ok(integer) = raw.parse::<i64>() {
        return EditValue::from(integer);
    }
    if let Ok(float) = raw.parse::<f64>()
        && raw.contains('.')
    {
        return EditValue::from(float);
    }
    EditValue::from(raw)
}

fn set_dotted_key(document: &mut Document, key: &str, new_value: EditValue) -> Result<(), String> {
    let segments: Vec<&str> = key.split('.').collect();
    let mut table = document.root_mut();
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

fn set_padding(source: &str, spec: &Padding) -> Result<Document, String> {
    let mut document = if source.trim().is_empty() {
        Document::new()
    } else {
        source
            .parse::<Document>()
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
        padding.remove("max_content_width");
    }
    if let Some(height) = spec.max_content_height {
        padding["max_content_height"] = value(i64::from(height));
    } else {
        padding.remove("max_content_height");
    }
    padding["horizontal_alignment"] = value(spec.horizontal_alignment);
    padding["vertical_alignment"] = value(spec.vertical_alignment);
    Ok(document)
}

/// Applies `edit` to `source` as BMUX does, returning the written document or the error.
pub fn edit_output(source: &str, edit: &Edit) -> String {
    let outcome = std::panic::catch_unwind(|| match edit {
        Edit::Set(key, raw) => match source.parse::<Document>() {
            Ok(mut document) => match set_dotted_key(&mut document, key, parse_cli_value(raw)) {
                Ok(()) => format!("ok\n{document}"),
                Err(error) => format!("err\n{error}"),
            },
            Err(error) => format!("parse error\n{error}"),
        },
        Edit::ActiveProfile(profile) => match source.parse::<Document>() {
            Ok(mut document) => {
                match set_dotted_key(
                    &mut document,
                    "composition.active_profile",
                    (*profile).into(),
                ) {
                    Ok(()) => format!("ok\n{document}"),
                    Err(error) => format!("err\n{error}"),
                }
            }
            Err(error) => format!("parse error\n{error}"),
        },
        Edit::Padding(spec) => match set_padding(source, spec) {
            Ok(document) => format!("ok\n{document}"),
            Err(error) => format!("err\n{error}"),
        },
    });
    outcome.unwrap_or_else(|_| "panic".to_owned())
}

fn debug_result<T: std::fmt::Debug>(result: Result<T, bmux_toml::Error>) -> String {
    match result {
        Ok(value) => format!("ok {value:?}"),
        Err(error) => format!("err {error}"),
    }
}

macro_rules! bmux_de {
    ($records:ident, $name:expr, $ty:ty, $text:expr) => {{
        $records.case($name);
        $records.section("from_str", &debug_result(bmux_toml::from_str::<$ty>($text)));
        let from_value = match bmux_toml::from_str::<Value>($text) {
            Ok(value) => debug_result(bmux_toml::from_value::<$ty>(value)),
            Err(_) => "no value".to_owned(),
        };
        $records.section("from_value", &from_value);
    }};
}

macro_rules! bmux_ser {
    ($records:ident, $name:expr, $value:expr) => {{
        let value = $value;
        $records.case($name);
        let written = |result: Result<String, bmux_toml::SerializeError>| match result {
            Ok(text) => format!("ok\n{text}"),
            Err(error) => format!("err\n{error}\n{error:?}"),
        };
        $records.section("to_string", &written(bmux_toml::to_string(&value)));
        $records.section(
            "to_string_pretty",
            &written(bmux_toml::to_string_pretty(&value)),
        );
        let converted = bmux_toml::to_value(&value);
        $records.section(
            "to_value",
            &match &converted {
                Ok(converted) => format!("ok\n{}", dumped(converted)),
                Err(error) => format!("err\n{error}"),
            },
        );
        if let Ok(converted) = converted {
            $records.section("value_inline", &converted.to_string());
        }
    }};
}

/// Typed deserialization and serialization records.
pub fn typed_records(records: &mut Records) {
    use super::typed::{
        Binding, Config, ESCAPES, EmptyTables, Flattened, FloatKeyMap, Floatkey, Floats, General,
        MapKeys, Mixed, MixedArray, MixedItem, Mode, Nested, NestedOptions, Newtype, Numbers,
        Owner, Plugin, Renamed, Shape, Shapes, Strict, Tagged, Unrepresentable, Untagged,
        ValueAfterTable, VecOfVecTables, WithHashMap, WithNewtype, WithTagged, WithUntagged,
    };
    use std::collections::{BTreeMap, HashMap};
    macro_rules! de {
        ($name:expr, $ty:ty, $text:expr) => {
            bmux_de!(records, $name, $ty, $text)
        };
    }
    macro_rules! ser {
        ($name:expr, $value:expr) => {
            bmux_ser!(records, $name, $value)
        };
    }
    deserialize_cases!(de, Value, TomlTable);
    serialize_cases!(ser);
}
