// A string, byte buffer, list or map already holds its contents on the heap,
// so `@boxed` refuses it.
bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

interface i {
    record r { @boxed names: list<string> }
}
"#
);

fn main() {}
