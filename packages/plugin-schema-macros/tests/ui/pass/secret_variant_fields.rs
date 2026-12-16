// `@secret` on a variant case field redacts it from `Debug` exactly as on a
// record field; the rest of the output keeps the derived layout, and the wire
// form is unchanged.
#![deny(warnings)]
bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

capability A_SEND = p.a.send;

@capability(A_SEND)
interface a {
    variant credential {
        @default anonymous,
        token { label: string, @secret value: string, f: u32 },
        key { @secret material: bytes },
    }

    @tag("kind")
    variant tagged {
        login { user: string, @secret password: string },
    }

    command send(credential: credential) -> unit;
}
"#
);

fn main() {
    let token = a::Credential::Token {
        label: "ci".to_owned(),
        value: "hunter2".to_owned(),
        f: 7,
    };
    assert_eq!(
        format!("{token:?}"),
        r#"Token { label: "ci", value: "[REDACTED]", f: 7 }"#
    );
    assert_eq!(
        format!(
            "{:?}",
            a::Credential::Key {
                material: vec![1, 2]
            }
        ),
        r#"Key { material: "[REDACTED]" }"#
    );
    assert_eq!(format!("{:?}", a::Credential::default()), "Anonymous");
    let alternate = format!("{token:#?}");
    assert!(alternate.contains("value: \"[REDACTED]\",\n") && !alternate.contains("hunter2"));
    let login = a::Tagged::Login {
        user: "u".to_owned(),
        password: "p4ss".to_owned(),
    };
    assert!(!format!("{login:?}").contains("p4ss"));

    let bytes = bmux_plugin_sdk::encode_service_message(&token).unwrap();
    let back: a::Credential = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
    assert_eq!(back, token);
}
