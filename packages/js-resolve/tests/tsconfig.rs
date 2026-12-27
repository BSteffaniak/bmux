//! The settings for elements and decorators in `tsconfig.json`.

#![cfg(unix)]

mod support;

use bmux_js_resolve::{Code, CompilerSettings, Resolver};
use support::{RealFiles, Tree};

/// The settings of `from`, with the file relative to the tree, or the error's message.
fn settings(tree: &Tree, from: &str) -> Result<String, String> {
    let resolver = Resolver::new(RealFiles);
    let root = tree.root().to_str().unwrap().to_string() + "/";
    match resolver.compiler_settings(&tree.path(from)) {
        Ok(CompilerSettings {
            file,
            jsx,
            factory,
            fragment,
            import_source,
            ..
        }) => {
            let file = file.map(|file| file.to_str().unwrap().replace(&root, ""));
            let all = [file, jsx, factory, fragment, import_source];
            Ok(all.map(|value| value.unwrap_or("-".into())).join(" "))
        }
        Err(error) => {
            assert_eq!(error.code, Code::InvalidSettings);
            Err(error.message.replace(&root, ""))
        }
    }
}

fn jsx(value: &str) -> String {
    format!(r#"{{"compilerOptions": {{"jsx": "{value}"}}}}"#)
}

#[test]
fn the_nearest_file_counts() {
    let tree = Tree::new();
    tree.file("tsconfig.json", &jsx("outer"));
    tree.directory("a/b");
    tree.file("c/tsconfig.json", "{}");
    tree.file("d/jsconfig.json", &jsx("javascript"));
    tree.file("e/jsconfig.json", &jsx("javascript"));
    tree.file("e/tsconfig.json", &jsx("typescript"));
    tree.directory("f/tsconfig.json");
    tree.directory("node_modules/g/h");
    tree.file("node_modules/i/tsconfig.json", &jsx("package"));
    for (from, expected) in [
        ("", "tsconfig.json outer - - -"),
        ("a/b", "tsconfig.json outer - - -"),
        ("c", "c/tsconfig.json - - - -"),
        ("d", "d/jsconfig.json javascript - - -"),
        ("e", "e/tsconfig.json typescript - - -"),
        ("f", "tsconfig.json outer - - -"),
        ("node_modules/g/h", "- - - - -"),
        (
            "node_modules/i",
            "node_modules/i/tsconfig.json package - - -",
        ),
    ] {
        assert_eq!(settings(&tree, from).as_deref(), Ok(expected), "{from}");
    }
}

#[test]
fn people_write_it_by_hand() {
    for (text, expected) in [
        ("", "- - - -"),
        ("\u{feff}// nothing\n/* at all */", "- - - -"),
        (
            "{\n // a\n \"compilerOptions\": { /* b */ \"jsx\": \"c//d\", \"lib\": [\"e\",], \"jsxFactory\": \"f\", }, }",
            "c//d f - -",
        ),
        (
            r#"{"compilerOptions": {"jsxFragmentFactory": "a", "jsxImportSource": "b", "jsx": null}}"#,
            "- - a b",
        ),
        (
            "{\"files\": [], \"references\": [{\"path\": \"./a\"}]}",
            "- - - -",
        ),
    ] {
        let tree = Tree::new();
        tree.file("tsconfig.json", text);
        let expected = format!("tsconfig.json {expected}");
        assert_eq!(settings(&tree, ""), Ok(expected), "{text}");
    }
    for (text, message) in [
        ("{", "a key in double quotes is missing at line 1, column 2"),
        ("{,}", "a key in double quotes is missing"),
        ("{\"a\": [,]}", "a value is missing"),
        ("{} /* a", "something follows the value"),
        (
            "{\"compilerOptions\": {\"jsx\": 1}}",
            "\"jsx\" is no string",
        ),
        ("{\"extends\": [1]}", "\"extends\" has more than strings"),
        (
            "{\"extends\": \"./gone\"}",
            "it extends './gone', which is not there",
        ),
        (
            "{\"extends\": \"gone\"}",
            "it extends 'gone', which is not there",
        ),
        ("{\"extends\": \"./tsconfig.json\"}", "it extends itself"),
    ] {
        let tree = Tree::new();
        tree.file("tsconfig.json", text);
        let error = settings(&tree, "").expect_err(text);
        assert!(error.starts_with("Invalid settings "), "{error}");
        assert!(error.contains(message), "{text}: {error}");
    }
    let tree = Tree::new();
    tree.file("tsconfig.json", &" ".repeat((1 << 20) + 1));
    assert!(
        settings(&tree, "")
            .unwrap_err()
            .contains("larger than 1 MB")
    );
    let tree = Tree::new();
    if tree.closed("tsconfig.json", "{}") {
        let error = settings(&tree, "").unwrap_err();
        assert!(
            error.starts_with("Cannot read settings tsconfig.json: "),
            "{error}"
        );
    }
}

/// What decorators and fields are for a file with these options.
fn classes(options: &str) -> Result<[bool; 4], String> {
    let tree = Tree::new();
    let text = format!(r#"{{"compilerOptions": {{{options}}}}}"#);
    tree.file("tsconfig.json", &text);
    let resolver = Resolver::new(RealFiles);
    let settings = resolver.compiler_settings(tree.root());
    let settings = settings.map_err(|error| error.message)?;
    Ok([
        settings.experimental_decorators == Some(true),
        settings.decorator_metadata == Some(true),
        settings.has_strict_nulls(),
        settings.defines_fields().map_err(|error| error.message)?,
    ])
}

#[test]
fn settings_for_classes() {
    for (options, expected) in [
        ("", [false, false, false, false]),
        (
            r#""experimentalDecorators": true, "emitDecoratorMetadata": true, "strict": true"#,
            [true, true, true, false],
        ),
        (
            r#""strict": true, "strictNullChecks": false"#,
            [false, false, false, false],
        ),
        (r#""strictNullChecks": true"#, [false, false, true, false]),
        (
            r#""strictNullChecks": null, "strict": true"#,
            [false, false, true, false],
        ),
    ] {
        assert_eq!(classes(options), Ok(expected), "{options}");
    }
    for (options, defines) in [
        (r#""target": "ES5""#, false),
        (r#""target": "es6""#, false),
        (r#""target": "ES2021""#, false),
        (r#""target": "es2022""#, true),
        (r#""target": "ES2024""#, true),
        (r#""target": "ESNext""#, true),
        (r#""target": "es3", "module": "NodeNext""#, true),
        (r#""target": "es2021", "module": "node20""#, false),
        (r#""module": "node16""#, true),
        (r#""module": "esnext""#, false),
        (r#""target": "es5", "useDefineForClassFields": true"#, true),
        (
            r#""target": "es2022", "useDefineForClassFields": false"#,
            false,
        ),
    ] {
        assert_eq!(classes(options).unwrap()[3], defines, "{options}");
    }
    for (options, message) in [
        (r#""target": "new""#, "\"target\": \"new\" is no version"),
        (r#""target": 2022"#, "\"target\" is no string"),
        (r#""strict": "yes""#, "\"strict\" is no boolean"),
    ] {
        let error = classes(options).unwrap_err();
        assert!(error.ends_with(message), "{error}");
    }
    // Without any file, they are what JavaScript says.
    let tree = Tree::new();
    tree.directory("node_modules/a");
    let resolver = Resolver::new(RealFiles);
    let settings = resolver.compiler_settings(&tree.path("node_modules/a"));
    assert_eq!(settings.unwrap().defines_fields(), Ok(true));
}

#[test]
fn settings_can_extend_others() {
    let tree = Tree::new();
    let extends = |name: &str| format!(r#"{{"extends": {name}}}"#);
    tree.file("base.json", &jsx("base"));
    tree.file(
        "factory.json",
        r#"{"compilerOptions": {"jsxFactory": "h"}}"#,
    );
    tree.file("node_modules/a/tsconfig.json", &jsx("a"));
    tree.file("node_modules/b/package.json", r#"{"tsconfig": "./c.json"}"#);
    tree.file("node_modules/b/c.json", &jsx("b"));
    tree.file("node_modules/@d/e/f.json", &jsx("f"));
    tree.file(
        "node_modules/g/package.json",
        r#"{"exports": {"./settings": "./inner/g.json"}}"#,
    );
    tree.file("node_modules/g/inner/g.json", &jsx("g"));
    tree.file("store/i/tsconfig.json", r#"{"extends": "j"}"#);
    tree.file("store/node_modules/j/tsconfig.json", &jsx("j"));
    tree.link("node_modules/i", "../store/i");
    for (index, (text, expected)) in [
        (extends(r#""../base.json""#), "base -"),
        (extends(r#""../base""#), "base -"),
        (extends(r#"["../base", "../factory.json"]"#), "base h"),
        (extends(r#"["../base", "a"]"#), "a -"),
        (extends(r#"["a", "../base"]"#), "base -"),
        (extends(r#""a/tsconfig.json""#), "a -"),
        (extends(r#""a/tsconfig""#), "a -"),
        (extends(r#""b""#), "b -"),
        (extends(r#""@d/e/f""#), "f -"),
        (extends(r#""g/settings""#), "g -"),
        (extends(r#""i""#), "j -"),
        (
            r#"{"compilerOptions": {"jsx": "own"}, "extends": ["../base", "../factory"]}"#.into(),
            "own h",
        ),
        (
            r#"{"compilerOptions": {"jsx": null}, "extends": "../base"}"#.into(),
            "- -",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let directory = format!("p{index}");
        tree.file(&format!("{directory}/tsconfig.json"), &text);
        let expected = format!("{directory}/tsconfig.json {expected} - -");
        assert_eq!(settings(&tree, &directory), Ok(expected), "{text}");
    }
    // Each reads two more.
    for index in 0..40 {
        let next = format!("./{}.json", index + 1);
        let text = extends(&format!(r#"["{next}", "{next}"]"#));
        tree.file(&format!("many/{index}.json"), &text);
    }
    tree.file("many/40.json", "{}");
    tree.file("many/tsconfig.json", &extends(r#""./0""#));
    let error = settings(&tree, "many").unwrap_err();
    assert!(error.contains("too many files"), "{error}");
}
