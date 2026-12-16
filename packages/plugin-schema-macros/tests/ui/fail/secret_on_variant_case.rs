// `@secret` marks a field; a variant case itself cannot be secret.
bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

interface i {
    variant credential { @secret token { value: string } }
}
"#
);

fn main() {}
