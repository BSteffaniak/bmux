// `@boxed` holds a record or variant case field behind a `Box` (an optional
// one as `Option<Box<T>>`), shrinking the generated type without changing
// the wire: the boxed and plain contracts share their identity and encode
// every value to the same bytes.
#![deny(warnings)]

mod boxed {
    bmux_plugin_schema_macros::schema_inline!(
        r#"
plugin p version 1;

capability E_READ = p.e.read;

@capability(E_READ)
interface e {
    enum level { low, @default high }

    record detail { code: u64, message: string, hint: string?, extra: list<string> }

    variant failure {
        @default unknown,
        rejected { @boxed detail: detail, @boxed cause: detail?, @boxed @default(low) level: level },
        limited { @boxed @secret detail: detail },
    }

    record report { @boxed first: detail, @default(3) @boxed retries: u8?, last: failure }

    query get(report: report) -> failure;
}
"#
    );
}

mod plain {
    bmux_plugin_schema_macros::schema_inline!(
        r#"
plugin p version 1;

capability E_READ = p.e.read;

@capability(E_READ)
interface e {
    enum level { low, @default high }

    record detail { code: u64, message: string, hint: string?, extra: list<string> }

    variant failure {
        @default unknown,
        rejected { detail: detail, cause: detail?, @default(low) level: level },
        limited { @secret detail: detail },
    }

    record report { first: detail, @default(3) retries: u8?, last: failure }

    query get(report: report) -> failure;
}
"#
    );
}

fn detail(code: u64) -> boxed::e::Detail {
    boxed::e::Detail {
        code,
        message: "m".to_owned(),
        hint: None,
        extra: vec!["x".to_owned()],
    }
}

fn main() {
    use boxed::e as b;
    use plain::e as p;

    assert_eq!(b::SERVICE_CONTRACT, p::SERVICE_CONTRACT);
    assert!(std::mem::size_of::<b::Failure>() < std::mem::size_of::<p::Failure>());
    // Three boxes and the case tag.
    assert!(std::mem::size_of::<b::Failure>() <= 4 * std::mem::size_of::<usize>());

    let failure = b::Failure::Rejected {
        detail: Box::new(detail(1)),
        cause: Some(Box::new(detail(2))),
        level: Box::new(b::Level::High),
    };
    let bytes = bmux_plugin_sdk::encode_service_message(&failure).unwrap();
    let unboxed: p::Failure = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
    assert_eq!(
        bmux_plugin_sdk::encode_service_message(&unboxed).unwrap(),
        bytes
    );
    let back: b::Failure = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
    assert_eq!(back, failure);

    // Absent defaults decode into their boxes.
    let json = serde_json::json!({"first": {"code": 4, "message": "", "extra": []}, "last": {"rejected": {"detail": {"code": 5, "message": "", "extra": []}}}});
    let report: b::Report = serde_json::from_value(json).unwrap();
    assert_eq!(report.retries, Some(Box::new(3)));
    assert_eq!(report.first.code, 4);
    let b::Failure::Rejected { cause, level, .. } = &report.last else {
        panic!("rejected");
    };
    assert_eq!((cause, level.as_ref()), (&None, &b::Level::Low));

    let limited = b::Failure::Limited {
        detail: Box::new(detail(9)),
    };
    assert_eq!(
        format!("{limited:?}"),
        r#"Limited { detail: "[REDACTED]" }"#
    );
}
