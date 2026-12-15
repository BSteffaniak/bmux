// Keywords are member names wherever only a name can stand: fields,
// parameters, cases and flags. A Rust keyword becomes a raw identifier
// (`r#enum`), and serde keeps the BPDL name on the wire.
bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

capability I_READ = p.i.read;

@capability(I_READ)
interface i {
    enum kind {
        @default version,
        enum,
        record,
    }

    flags mode { list, map }

    variant change {
        version { version: u32 },
        @default unit,
    }

    @strict
    record header {
        version: u32,
        enum: kind,
        type: string,
        @default result: change,
        events: list<string>,
    }

    query get(version: u32, type: string) -> header;
}
"#
);

fn main() {
    let header = i::Header {
        version: 2,
        r#enum: i::Kind::Enum,
        r#type: "t".to_owned(),
        result: i::Change::Version { version: 3 },
        events: vec![],
    };
    let bytes = bmux_plugin_sdk::encode_service_message(&header).unwrap();
    let back: i::Header = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
    assert_eq!(back, header);
    assert_eq!(i::Kind::default(), i::Kind::Version);
    assert!(i::Mode::all().contains(i::Mode::LIST.union(i::Mode::MAP)));
    let _ = i::client::GetRequest {
        version: 1,
        r#type: String::new(),
    };
}
