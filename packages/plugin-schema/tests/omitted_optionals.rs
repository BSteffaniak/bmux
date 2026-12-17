//! Optional (`T?`) fields are written only when set: the serde attributes
//! every generated struct position carries, and the exception for a
//! `@default(literal)` optional. (Omission is not identity-bearing; the
//! repository pins in `repo_contracts.rs` hold that.)

use bmux_plugin_schema::codegen_rust::{ImportMap, emit, emit_types};

const OMIT: &str = "#[serde(default, skip_serializing_if = \"::core::option::Option::is_none\")]";

const SOURCE: &str = r#"
plugin acme.sparse version 1;

capability R = acme.sparse.r;

@capability(R)
@interface-version(1)
interface sparse {
    record lenient { note: string?, @boxed detail: lenient?, count: u32 }

    @strict
    record strict-rec { note: string?, blob: bytes?, @default flag: bool?, @default(3) retries: u8? }

    variant event { idle, moved { from: u32?, to: u32 } }

    query find(name: string?, limit: u32) -> lenient;
}

extension-point panel version 1 {
    data { id: string, order: u32? }
    interface { query render(hint: string?) -> string; }
}
"#;

#[test]
fn every_generated_struct_omits_an_unset_optional() {
    let schema = bmux_plugin_schema::compile(SOURCE).unwrap_or_else(|error| panic!("{error}"));
    let rust = emit(&schema);
    for field in [
        "pub note: Option<String>,",
        "pub detail: Option<::std::boxed::Box<Lenient>>,",
        "pub flag: Option<bool>,",
        "from: Option<u32>,",
        "pub name: Option<String>,",
        "pub order: Option<u32>,",
        "hint: Option<String>,",
    ] {
        assert!(
            rust.contains(&format!("{OMIT}\n")) && rust.lines().any(|line| line.trim() == field),
            "missing {field:?}\n{rust}"
        );
        let at = rust.find(field).unwrap();
        let before = rust[..at].trim_end().lines().last().unwrap().trim();
        assert_eq!(before, OMIT, "{field}");
    }
    // `bytes?` keeps its adapter after the omission attributes.
    assert!(
        rust.contains(&format!(
            "{OMIT}\n        #[serde(with = \"bmux_codec::serde_bytes_vec::option\")]\n        pub blob: Option<Vec<u8>>,"
        )),
        "{rust}"
    );
    // A `@default(literal)` optional keeps writing `None`: omitting it would
    // decode as `Some(3)`.
    assert!(
        rust.contains(
            "#[serde(default = \"__bpdl_default_strict_rec_retries\")]\n        pub retries: Option<u8>,"
        ),
        "{rust}"
    );
    // Required fields carry no omission.
    let count = rust.find("pub count: u32").unwrap();
    assert!(!rust[..count].trim_end().ends_with(OMIT));
    // The data-types-only emission matches.
    let types = emit_types(&schema, &ImportMap::new());
    assert!(
        types.contains(&format!("{OMIT}\n        pub note: Option<String>,")),
        "{types}"
    );
}
