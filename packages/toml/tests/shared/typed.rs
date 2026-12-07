// Typed serde cases shared by the fixture generator (tools/toml-reference, which runs them
// through the TOML crates BMUX used before) and by `tests/fixtures.rs` (which runs them through
// bmux_toml). Each side defines the `de` and `ser` macros the case lists call.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, PartialEq, Default)]
#[serde(default)]
pub struct General {
    pub shell: Option<String>,
    pub scrollback_limit: u32,
    pub enabled: bool,
    pub ratio: f32,
    pub tags: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Strict {
    pub name: String,
    pub count: u8,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct Renamed {
    pub first_name: String,
    pub last_seen_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Normal,
    Insert,
    Visual,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum Shape {
    Point,
    Circle(f64),
    Rect(u32, u32),
    Polygon { sides: u8, label: Option<String> },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Tagged {
    Command { run: String },
    Plugin { id: String, args: Vec<String> },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(untagged)]
pub enum Untagged {
    Number(i64),
    Text(String),
    List(Vec<i64>),
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Binding {
    pub key: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Plugin {
    pub id: String,
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, i64>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub plugins: Vec<Plugin>,
    #[serde(default)]
    pub modes: BTreeMap<String, Mode>,
    pub theme: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Mixed {
    pub title: String,
    pub owner: Owner,
    pub version: u16,
    pub tables: Vec<Owner>,
    pub after: Option<bool>,
    pub numbers: Vec<Vec<i32>>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Owner {
    pub name: String,
    pub age: Option<u8>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Flattened {
    pub id: String,
    #[serde(flatten)]
    pub rest: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Shapes {
    pub shapes: Vec<Shape>,
    pub main: Shape,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WithTagged {
    pub actions: Vec<Tagged>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WithUntagged {
    pub values: Vec<Untagged>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Numbers {
    pub small: u8,
    pub signed: i8,
    pub big: u64,
    pub float: f64,
    pub single: char,
    pub pair: (u8, String),
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Newtype(pub u32);

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WithNewtype {
    pub id: Newtype,
    pub ids: Vec<Newtype>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct MapKeys {
    pub by_number: BTreeMap<u32, String>,
    pub by_bool: BTreeMap<bool, String>,
    pub by_mode: BTreeMap<Mode, String>,
}

impl PartialOrd for Mode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Mode {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.clone() as u8).cmp(&(other.clone() as u8))
    }
}

impl Eq for Mode {}

#[derive(Serialize, Debug)]
pub struct ValueAfterTable {
    pub first: i64,
    pub table: Owner,
    pub second: i64,
    pub list: Vec<Owner>,
    pub third: String,
}

#[derive(Serialize, Debug)]
pub struct Unrepresentable {
    pub unit: (),
}

#[derive(Serialize, Debug)]
pub struct NestedOptions {
    pub top: Option<Option<i64>>,
    pub table: Option<Owner>,
    pub missing: Option<Owner>,
}

#[derive(Serialize, Debug)]
pub struct Escapes {
    pub plain: &'static str,
    pub quote: &'static str,
    pub apostrophe: &'static str,
    pub both: &'static str,
    pub newline: &'static str,
    pub control: &'static str,
    pub backslash: &'static str,
    pub unicode: &'static str,
    pub empty: &'static str,
    pub triple_quotes: &'static str,
    #[serde(rename = "key with spaces")]
    pub spaced: i64,
    #[serde(rename = "")]
    pub empty_key: i64,
    #[serde(rename = "dotted.key")]
    pub dotted: i64,
    #[serde(rename = "quote\"key")]
    pub quote_key: i64,
}

#[derive(Serialize, Debug)]
pub struct Floats {
    pub values: Vec<f64>,
    pub single: f32,
    pub nan: f64,
    pub negative_nan: f64,
}

#[derive(Serialize, Debug)]
pub struct WithHashMap {
    pub map: HashMap<String, i64>,
}

pub const ESCAPES: Escapes = Escapes {
    plain: "plain text: a/b.c",
    quote: "say \"hi\"",
    apostrophe: "it's",
    both: "it's \"both\"",
    newline: "line one\nline two",
    control: "bell\u{7} tab\t",
    backslash: "C:\\path\\to",
    unicode: "héllo ✓ \u{1F600}",
    empty: "",
    triple_quotes: "a \"\"\"quoted\"\"\" b\nnext",
    spaced: 1,
    empty_key: 2,
    dotted: 3,
    quote_key: 4,
};

/// Calls `de!(name, Type, text)` for each deserialization case; `$value` and `$table` are the
/// implementation's untyped value and table types.
macro_rules! deserialize_cases {
    ($de:ident, $value:ty, $table:ty) => {
        $de!("config_full", Config, r#"
theme = "dark"

[general]
shell = "/bin/zsh"
scrollback_limit = 10_000
enabled = true
ratio = 0.5
tags = ["a", "b"]

[[bindings]]
key = "ctrl+a"
action = "split"
mode = "normal"

[[bindings]]
key = "q"
action = "quit"

[[plugins]]
id = "bmux.tabs"
enabled = false
settings = { width = 20, height = -3 }

[modes]
default = "insert"
"#);
        $de!("config_empty", Config, "");
        $de!("config_wrong_type", Config, "[general]\nscrollback_limit = \"many\"\n");
        $de!("config_negative_u32", Config, "[general]\nscrollback_limit = -1\n");
        $de!("config_float_for_int", Config, "[general]\nscrollback_limit = 1.5\n");
        $de!("config_bad_mode", Config, "[[bindings]]\nkey = \"a\"\naction = \"b\"\nmode = \"replace\"\n");
        $de!("config_missing_field", Config, "[[bindings]]\nkey = \"a\"\n");
        $de!("config_table_for_array", Config, "[bindings]\nkey = \"a\"\n");
        $de!("config_array_for_table", Config, "general = [1, 2]\n");
        $de!("config_inline_general", Config, "general = { shell = \"sh\", tags = [] }\n");
        $de!("config_bad_nested", Config, "[[plugins]]\nid = \"x\"\nenabled = true\nsettings = { width = \"wide\" }\n");
        $de!("config_theme_int", Config, "theme = 5\n");
        $de!("strict_ok", Strict, "name = \"n\"\ncount = 3\n");
        $de!("strict_unknown", Strict, "name = \"n\"\ncount = 3\nextra = true\n");
        $de!("strict_overflow", Strict, "name = \"n\"\ncount = 300\n");
        $de!("strict_missing_count", Strict, "name = \"n\"\n");
        $de!("strict_missing_all", Strict, "# nothing here\n");
        $de!("strict_note", Strict, "name = 'n'\ncount = 0\nnote = \"\"\"\nmulti\nline\"\"\"\n");
        $de!("renamed", Renamed, "first-name = \"Ada\"\nlast-seen-at = 1815\n");
        $de!("renamed_wrong", Renamed, "first_name = \"Ada\"\n");
        $de!("shapes", Shapes, r#"
shapes = ["Point", { Circle = 1.5 }, { Rect = [2, 3] }, { Polygon = { sides = 5 } }]
[main.Polygon]
sides = 3
label = "tri"
"#);
        $de!("shape_unknown_variant", Shapes, "shapes = [\"Hexagon\"]\nmain = \"Point\"\n");
        $de!("shape_two_keys", Shapes, "shapes = [{ Circle = 1.0, Point = [] }]\nmain = \"Point\"\n");
        $de!("shape_empty_table", Shapes, "shapes = [{}]\nmain = \"Point\"\n");
        $de!("shape_integer", Shapes, "shapes = [5]\nmain = \"Point\"\n");
        $de!("shape_tuple_len", Shapes, "shapes = [{ Rect = [1] }]\nmain = \"Point\"\n");
        $de!("shape_tuple_table", Shapes, "shapes = [{ Rect = { 0 = 1, 1 = 2 } }]\nmain = \"Point\"\n");
        $de!("shape_tuple_table_bad", Shapes, "shapes = [{ Rect = { 0 = 1, 2 = 2 } }]\nmain = \"Point\"\n");
        $de!("shape_struct_extra", Shapes, "shapes = []\nmain = { Polygon = { sides = 4, color = \"red\" } }\n");
        $de!("shape_unit_with_data", Shapes, "shapes = [{ Point = [1] }]\nmain = \"Point\"\n");
        $de!("shape_unit_table", Shapes, "shapes = [{ Point = { a = 1 } }]\nmain = \"Point\"\n");
        $de!("shape_unit_scalar", Shapes, "shapes = [{ Point = 1 }]\nmain = \"Point\"\n");
        $de!("shape_newtype_as_string", Shapes, "shapes = [\"Circle\"]\nmain = \"Point\"\n");
        $de!("tagged", WithTagged, "[[actions]]\nkind = \"command\"\nrun = \"ls\"\n\n[[actions]]\nkind = \"plugin\"\nid = \"p\"\nargs = [\"x\"]\n");
        $de!("tagged_unknown", WithTagged, "[[actions]]\nkind = \"script\"\n");
        $de!("tagged_missing_tag", WithTagged, "[[actions]]\nrun = \"ls\"\n");
        $de!("untagged", WithUntagged, "values = [1, \"two\", [3]]\n");
        $de!("untagged_bad", WithUntagged, "values = [true]\n");
        $de!("numbers", Numbers, "small = 255\nsigned = -128\nbig = 18446744073709551615\nfloat = 1e10\nsingle = \"x\"\npair = [1, \"one\"]\n");
        $de!("numbers_u64_overflow", Numbers, "small = 1\nsigned = 1\nbig = 18446744073709551616\nfloat = 1.0\nsingle = \"x\"\npair = [1, \"a\"]\n");
        $de!("numbers_float_overflow", Numbers, "small = 1\nsigned = 1\nbig = 1\nfloat = 1e999\nsingle = \"x\"\npair = [1, \"a\"]\n");
        $de!("numbers_char_long", Numbers, "small = 1\nsigned = 1\nbig = 1\nfloat = inf\nsingle = \"xy\"\npair = [1, \"a\"]\n");
        $de!("numbers_tuple_short", Numbers, "small = 1\nsigned = -129\nbig = 1\nfloat = nan\nsingle = \"x\"\npair = [1]\n");
        $de!("numbers_hex", Numbers, "small = 0xff\nsigned = -0\nbig = 0o777\nfloat = -0.0\nsingle = \"\\u00e9\"\npair = [0b11, '']\n");
        $de!("newtype", WithNewtype, "id = 7\nids = [1, 2]\n");
        $de!("newtype_bad", WithNewtype, "id = \"seven\"\nids = []\n");
        $de!("map_keys", MapKeys, "[by_number]\n1 = \"one\"\n10 = \"ten\"\n[by_bool]\ntrue = \"yes\"\n[by_mode]\nnormal = \"n\"\n");
        $de!("map_keys_bad_number", MapKeys, "[by_number]\none = \"one\"\n[by_bool]\n[by_mode]\n");
        $de!("map_keys_bad_bool", MapKeys, "[by_number]\n[by_bool]\nyes = \"y\"\n[by_mode]\n");
        $de!("map_keys_bad_mode", MapKeys, "[by_number]\n[by_bool]\n[by_mode]\nreplace = \"r\"\n");
        $de!("flattened", Flattened, "id = \"x\"\nother = \"y\"\nmore = \"z\"\n");
        $de!("flattened_bad", Flattened, "id = \"x\"\nother = 1\n");
        $de!("mixed", Mixed, "title = \"t\"\nversion = 3\nnumbers = [[1, 2], [3]]\n[owner]\nname = \"o\"\nage = 40\n[[tables]]\nname = \"a\"\n");
        $de!("mixed_deep_error", Mixed, "title = \"t\"\nversion = 3\nnumbers = [[1, 2], [\"x\"]]\n[owner]\nname = \"o\"\n[[tables]]\nname = \"a\"\n");
        $de!("mixed_age_error", Mixed, "title = \"t\"\nversion = 3\nnumbers = []\ntables = []\n\n[owner]\nname = \"o\"\nage = 400\n");
        $de!("mixed_version_neg", Mixed, "title = \"t\"\nversion = -3\nnumbers = []\ntables = []\nowner = { name = \"o\" }\n");
        $de!("value_any", $value, "a = 1\nb = { c = [1.5, true, 1979-05-27T07:32:00Z] }\n[[d]]\ne = 'f'\n");
        $de!("value_datetimes", $value, "odt = 1979-05-27T00:32:00.999999-07:00\nldt = 1979-05-27T07:32:00\nld = 1979-05-27\nlt = 07:32:00\n");
        $de!("value_big_int", $value, "a = 99999999999999999999\n");
        $de!("value_u64_int", $value, "a = 18446744073709551615\n");
        $de!("table_any", $table, "x = 1\n[y]\nz = 2\n");
        $de!("map_string", BTreeMap<String, String>, "a = \"b\"\nc = 1\n");
        $de!("hashmap_i64", HashMap<String, i64>, "a = 1\n");
        $de!("vec_root", Vec<i64>, "a = 1\n");
        $de!("option_root", Option<General>, "shell = \"x\"\n");
        $de!("unit_root", (), "");
        $de!("bool_root", bool, "");
        $de!("tuple_root", (i64, i64), "a = 1\n");
        $de!("string_root", String, "a = 1\n");
        $de!("crlf_error", Strict, "name = \"n\"\r\ncount = -1\r\n");
        $de!("multibyte_error", Strict, "name = \"ñandú\"\ncount = \"é\"\n");
        $de!("tab_error", Strict, "name\t=\t\"n\"\ncount\t=\t\"x\"\n");
        $de!("long_line_error", Strict, "name = \"n\"\ncount = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]\n");
        $de!("line_ten_error", Strict, "\n\n\n\n\n\n\n\n\nname = 1\ncount = 1\n");
        $de!("dotted_error", Config, "general.scrollback_limit = true\n");
        $de!("inline_error_span", Config, "general = { shell = \"sh\", scrollback_limit = { a = 1 } }\n");
    };
}

/// Calls `ser!(name, value)` for each serialization case.
macro_rules! serialize_cases {
    ($ser:ident) => {
        $ser!(
            "config",
            Config {
                general: General {
                    shell: Some("/bin/zsh".into()),
                    scrollback_limit: 10_000,
                    enabled: true,
                    ratio: 0.25,
                    tags: vec!["a".into(), "b c".into()],
                },
                bindings: vec![
                    Binding {
                        key: "ctrl+a".into(),
                        action: "split".into(),
                        mode: Some(Mode::Insert)
                    },
                    Binding {
                        key: "q".into(),
                        action: "quit".into(),
                        mode: None
                    },
                ],
                plugins: vec![Plugin {
                    id: "bmux.tabs".into(),
                    enabled: false,
                    settings: [("width".to_string(), 20), ("z".to_string(), -1)]
                        .into_iter()
                        .collect(),
                }],
                modes: [("default".to_string(), Mode::Visual)]
                    .into_iter()
                    .collect(),
                theme: None,
            }
        );
        $ser!(
            "config_default",
            Config {
                general: General::default(),
                bindings: Vec::new(),
                plugins: Vec::new(),
                modes: BTreeMap::new(),
                theme: Some("dark".into()),
            }
        );
        $ser!(
            "value_after_table",
            ValueAfterTable {
                first: 1,
                table: Owner {
                    name: "t".into(),
                    age: Some(3)
                },
                second: 2,
                list: vec![
                    Owner {
                        name: "a".into(),
                        age: None
                    },
                    Owner {
                        name: "b".into(),
                        age: Some(9)
                    }
                ],
                third: "three".into(),
            }
        );
        $ser!(
            "shapes",
            Shapes {
                shapes: vec![
                    Shape::Point,
                    Shape::Circle(1.5),
                    Shape::Rect(2, 3),
                    Shape::Polygon {
                        sides: 5,
                        label: None
                    },
                ],
                main: Shape::Polygon {
                    sides: 3,
                    label: Some("tri".into())
                },
            }
        );
        $ser!("shape_newtype_root", Shape::Circle(2.0));
        $ser!("shape_tuple_root", Shape::Rect(1, 2));
        $ser!(
            "shape_struct_root",
            Shape::Polygon {
                sides: 1,
                label: Some("x".into())
            }
        );
        $ser!("shape_unit_root", Shape::Point);
        $ser!(
            "tagged",
            WithTagged {
                actions: vec![
                    Tagged::Command { run: "ls".into() },
                    Tagged::Plugin {
                        id: "p".into(),
                        args: vec!["a".into(), "b".into()]
                    },
                ],
            }
        );
        $ser!(
            "untagged",
            WithUntagged {
                values: vec![
                    Untagged::Number(1),
                    Untagged::Text("t".into()),
                    Untagged::List(vec![1, 2, 3])
                ],
            }
        );
        $ser!(
            "numbers",
            Numbers {
                small: 255,
                signed: -128,
                big: u64::MAX,
                float: 1e10,
                single: 'x',
                pair: (1, "one".into()),
            }
        );
        $ser!(
            "newtype",
            WithNewtype {
                id: Newtype(7),
                ids: vec![Newtype(1), Newtype(2)]
            }
        );
        $ser!(
            "map_keys",
            MapKeys {
                by_number: [(1, "one".to_string()), (10, "ten".to_string())]
                    .into_iter()
                    .collect(),
                by_bool: [(true, "yes".to_string())].into_iter().collect(),
                by_mode: [(Mode::Normal, "n".to_string())].into_iter().collect(),
            }
        );
        $ser!(
            "flattened",
            Flattened {
                id: "x".into(),
                rest: [("other".to_string(), "y".to_string())]
                    .into_iter()
                    .collect(),
            }
        );
        $ser!(
            "mixed",
            Mixed {
                title: "t".into(),
                owner: Owner {
                    name: "o".into(),
                    age: None
                },
                version: 3,
                tables: vec![],
                after: Some(true),
                numbers: vec![vec![1, 2], vec![], vec![3]],
            }
        );
        $ser!("unrepresentable", Unrepresentable { unit: () });
        $ser!(
            "nested_options",
            NestedOptions {
                top: Some(None),
                table: Some(Owner {
                    name: "x".into(),
                    age: None
                }),
                missing: None,
            }
        );
        $ser!("escapes", ESCAPES);
        $ser!(
            "floats",
            Floats {
                values: vec![
                    0.0,
                    -0.0,
                    1.0,
                    1.5,
                    1e100,
                    1e-7,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    123456789.125
                ],
                single: 0.1,
                nan: f64::NAN,
                negative_nan: -f64::NAN,
            }
        );
        $ser!(
            "hashmap_single",
            WithHashMap {
                map: [("only".to_string(), 1)].into_iter().collect()
            }
        );
        $ser!("root_string", "text");
        $ser!("root_int", 5_i64);
        $ser!("root_vec", vec![1, 2]);
        $ser!("root_none", Option::<General>::None);
        $ser!("root_unit", ());
        $ser!(
            "map_int_keys",
            [(1_i64, "a".to_string())]
                .into_iter()
                .collect::<BTreeMap<i64, String>>()
        );
        $ser!(
            "map_float_keys",
            vec![(Floatkey(1.5), 1_i64)]
                .into_iter()
                .collect::<Vec<(Floatkey, i64)>>()
                .into_iter()
                .collect::<FloatKeyMap>()
        );
        $ser!(
            "vec_of_vec_tables",
            VecOfVecTables {
                rows: vec![vec![Owner {
                    name: "a".into(),
                    age: None
                }]]
            }
        );
        $ser!(
            "empty_tables",
            EmptyTables {
                a: BTreeMap::new(),
                b: Nested {
                    inner: BTreeMap::new()
                },
                list: vec![BTreeMap::new()]
            }
        );
        $ser!(
            "mixed_array",
            MixedArray {
                items: vec![
                    MixedItem::Table(Owner {
                        name: "a".into(),
                        age: None
                    }),
                    MixedItem::Int(1)
                ]
            }
        );
    };
}

#[derive(Serialize, Debug)]
pub struct VecOfVecTables {
    pub rows: Vec<Vec<Owner>>,
}

#[derive(Serialize, Debug)]
pub struct Nested {
    pub inner: BTreeMap<String, i64>,
}

#[derive(Serialize, Debug)]
pub struct EmptyTables {
    pub a: BTreeMap<String, i64>,
    pub b: Nested,
    pub list: Vec<BTreeMap<String, i64>>,
}

#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum MixedItem {
    Table(Owner),
    Int(i64),
}

#[derive(Serialize, Debug)]
pub struct MixedArray {
    pub items: Vec<MixedItem>,
}

/// A map whose keys serialize as floats (not allowed as TOML keys).
#[derive(Debug)]
pub struct Floatkey(pub f64);

impl Serialize for Floatkey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

#[derive(Debug)]
pub struct FloatKeyMap(pub Vec<(Floatkey, i64)>);

impl FromIterator<(Floatkey, i64)> for FloatKeyMap {
    fn from_iter<I: IntoIterator<Item = (Floatkey, i64)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Serialize for FloatKeyMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}
