//! Loading shaders as a user has them: files, directories and their mistakes.

use std::collections::BTreeMap;

use bmux_render_shaders::{
    AnimationMode, Duration, Limits, Origin, ParameterValues, RawValue, ShaderError, ShaderPackage,
    TargetKind, Value,
};
use proptest::prelude::*;

type Memory = BTreeMap<String, Vec<u8>>;

fn files(files: &[(&str, &str)]) -> Memory {
    files
        .iter()
        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
        .collect()
}

fn load(list: &[(&str, &str)]) -> Result<ShaderPackage, ShaderError> {
    ShaderPackage::from_files(&files(list), Origin::Memory, &Limits::default())
}

fn single(name: &str, text: &str) -> Result<ShaderPackage, ShaderError> {
    ShaderPackage::from_source(
        name,
        text.as_bytes().to_vec(),
        Origin::Memory,
        &Limits::default(),
    )
}

fn problems(result: Result<ShaderPackage, ShaderError>) -> String {
    result.map_or_else(|error| error.to_string(), |_| "nothing".into())
}

const HEAD: &str = "[shader]\nname = \"test\"\n";
const EFFECT: &str =
    "fn effect(pixel: FxPixel) -> vec4<f32> { return vec4<f32>(pixel.uv, 0.0, 1.0); }";

fn manifest(rest: &str) -> String {
    format!("{HEAD}{rest}\n[[pass]]\nsource = \"a.wgsl\"\n")
}

#[test]
fn shaders_other_people_wrote_for_ghostty_load_unchanged() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ghostty");
    let mut count = 0;
    for directory in ["sahaj-b", "kronecorylus"] {
        for file in std::fs::read_dir(root.join(directory)).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_none_or(|kind| kind != "glsl") {
                continue;
            }
            let package = ShaderPackage::load(&path, &Limits::default())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            assert_eq!(package.passes.len(), 1);
            assert!(package.moves(), "{}", path.display());
            count += 1;
        }
    }
    assert_eq!(count, 16);
}

#[test]
fn everything_shaders_use_of_glsl_translates() {
    let package = single("language.glsl", include_str!("glsl/language.glsl")).unwrap();
    assert_eq!(
        package.manifest.animation.mode,
        Some(AnimationMode::OnChange)
    );
    let facts = &package.passes[0].facts;
    assert!(facts.theme && facts.reacts());
    assert!(facts.frame.contains("cursor") && !facts.frame.contains("selection"));
}

#[test]
fn how_a_plain_file_moves_follows_from_what_it_reads() {
    let mode = |body: &str| {
        let source = format!("void mainImage(out vec4 c, in vec2 p) {{ {body} }}");
        single("a.glsl", &source).unwrap().manifest.animation.mode
    };
    assert_eq!(
        mode("c = texture(iChannel0, p / iResolution.xy);"),
        Some(AnimationMode::Static)
    );
    assert_eq!(mode("c = vec4(sin(iTime));"), Some(AnimationMode::Animated));
    assert_eq!(
        mode("c = vec4(iTime - iTimeCursorChange);"),
        Some(AnimationMode::OnChange)
    );
}

#[test]
fn mistakes_name_their_line_and_column() {
    let glsl = "#version 330\n// a comment\nvoid mainImage(out vec4 c, in vec2 p) {\n    c = texture2D(iChannel0, wrong);\n}\n";
    assert_eq!(
        problems(single("bad.glsl", glsl)),
        "bad.glsl:4:30: error: Unknown variable: wrong"
    );
    let wgsl = "fn effect(pixel: FxPixel) -> vec4<f32> {\n    return vec4<f32>(wrong);\n}";
    let text = problems(single("bad.wgsl", wgsl));
    assert!(
        text.starts_with("bad.wgsl:2:22: error: ") && text.contains("wrong"),
        "{text}"
    );
    assert_eq!(
        problems(single("none.wgsl", "fn other() {}")),
        "none.wgsl: error: there is no `fn effect(pixel: FxPixel) -> vec4<f32>`"
    );
    let kind = "fn effect(pixel: FxPixel) -> vec4<f32> {\n    return pixel.uv;\n}";
    let text = problems(single("kind.wgsl", kind));
    assert!(text.starts_with("kind.wgsl:2:"), "{text}");
    let toml = problems(load(&[(
        "shader.toml",
        "[shader]\nname = \"a\"\ncolour = 1\n",
    )]));
    assert!(toml.starts_with("shader.toml:3:"), "{toml}");
}

#[test]
fn a_shader_binds_nothing_itself() {
    let own =
        format!("@group(0) @binding(40) var<storage, read_write> many: array<u32>;\n{EFFECT}");
    let text = problems(single(
        "own.wgsl",
        &own.replace("pixel.uv,", "f32(many[0]), 0.0,"),
    ));
    assert!(text.contains("own.wgsl:1:"), "{text}");
    let entry = format!("@compute @workgroup_size(1) fn own() {{}}\n{EFFECT}");
    assert!(problems(single("entry.wgsl", &entry)).contains("entry points"));
}

#[test]
fn a_file_can_carry_its_manifest() {
    let source = format!(
        "//! [shader]\n//! name = \"tinted\"\n//! targets = [\"pane\"]\n//! [[parameter]]\n//! name = \"amount\"\n//! type = \"float\"\n//! default = 0.5\n//! [[pass]]\n//! source = \"any.wgsl\"\n{}",
        EFFECT.replace("0.0, 1.0", "params.amount, 1.0")
    );
    let package = single("tinted.wgsl", &source).unwrap();
    assert_eq!(package.manifest.targets, [TargetKind::Pane]);
    assert_eq!(package.manifest.parameters[0].label, "Amount");
    assert_eq!(package.files, ["tinted.wgsl"]);
    let broken = problems(single("tinted.wgsl", &source.replace("0.5", "\"x\"")));
    assert!(broken.starts_with("tinted.wgsl"), "{broken}");
}

#[test]
fn every_mistake_of_a_manifest_is_listed() {
    let rest = r#"
        [[warp]]
        kind = "barrel"
        amount = "missing"
        [[parameter]]
        name = "Bad Name"
        type = "float"
        default = 0.5
        [[parameter]]
        name = "far"
        type = "float"
        default = 7.0
        [[asset]]
        name = "image"
        path = "../../etc/passwd"
        [[pass]]
        name = "one"
        source = "a.wgsl"
        inputs = ["two", "nothing"]
        when = ["absent"]
        [[pass]]
        name = "two"
        source = "a.wgsl"
        scale = 9.0
    "#;
    let text = problems(load(&[
        ("shader.toml", &format!("{HEAD}{rest}")),
        ("a.wgsl", EFFECT),
    ]));
    for expected in [
        "the warp uses the parameter `missing`",
        "`Bad Name` cannot name a parameter",
        "the default 7 is outside its range",
        "`../../etc/passwd` is not a file inside",
        "`two` is not drawn yet",
        "there is no texture `nothing`",
        "`when` names the parameter `absent`",
        "scale 9 is not above 0",
    ] {
        assert!(text.contains(expected), "{expected} is not in\n{text}");
    }
}

#[test]
fn passes_say_when_they_settle_and_rest() {
    let rest = |first: &str, last: &str| {
        let text = format!(
            r#"{HEAD}
            [[parameter]]
            name = "shake"
            type = "float"
            default = 0.0
            [[parameter]]
            name = "fade"
            type = "float"
            default = 200.0
            max = 600.0
            [[feedback]]
            name = "trace"
            [[pass]]
            name = "remember"
            source = "a.wgsl"
            output = "trace"
            {first}
            [[pass]]
            name = "still"
            source = "a.wgsl"
            [[pass]]
            name = "last"
            source = "a.wgsl"
            {last}"#
        );
        load(&[("shader.toml", &text), ("a.wgsl", EFFECT)])
    };
    let loads = rest(
        "settle_ms = { parameter = \"fade\", times = 3.0 }\nevery_ms = 50.0",
        "inputs = [\"still\"]\nwhen = [\"shake|fade\"]\nwarped = true",
    )
    .expect("valid");
    let passes = &loads.manifest.passes;
    let values = ParameterValues::defaults(&loads.manifest.parameters);
    let seconds = |time: &Option<Duration>| time.as_ref().map(|time| time.seconds(&values));
    assert_eq!(seconds(&passes[0].settles), Some(0.6));
    assert_eq!(seconds(&passes[0].every), Some(0.05));
    assert!(passes[2].warped && passes[2].when.holds(&values));
    for (first, last, expected) in [
        ("settle_ms = -1.0", "", "not a number of milliseconds"),
        ("settle_ms = \"gone\"", "", "names the parameter `gone`"),
        ("", "settle_ms = 10.0", "`settle_ms`"),
        (
            "",
            "when = [\"shake\"]",
            "the last pass can have `when` only if",
        ),
        (
            "",
            "inputs = [\"still\"]\nwhen = [\"shake|gone\"]",
            "`gone`",
        ),
    ] {
        let text = problems(rest(first, last));
        assert!(text.contains(expected), "{expected} is not in\n{text}");
    }
}

#[test]
fn limits_are_checked() {
    let limits = Limits {
        passes: 1,
        ..Limits::default()
    };
    let text = manifest("[[pass]]\nsource = \"a.wgsl\"");
    let result = ShaderPackage::from_files(
        &files(&[("shader.toml", &text), ("a.wgsl", EFFECT)]),
        Origin::Memory,
        &limits,
    );
    assert!(problems(result).contains("2 passes is more than the 1 allowed"));
    let limits = Limits {
        instructions: 5,
        ..Limits::default()
    };
    let result = ShaderPackage::from_source("a.wgsl", EFFECT.into(), Origin::Memory, &limits);
    assert!(problems(result).contains("instructions"));
}

#[test]
fn a_directory_loads_from_disk_and_its_hash_follows_its_content() {
    let root = bmux_test_tmp::FixtureDir::create("shader-package").unwrap();
    let write = |name: &str, text: &str| std::fs::write(root.path().join(name), text).unwrap();
    write("shader.toml", &manifest(""));
    write("a.wgsl", EFFECT);
    let first = ShaderPackage::load(root.path(), &Limits::default()).unwrap();
    assert_eq!(first.files, ["a.wgsl", "shader.toml"]);
    let same = ShaderPackage::load(&root.path().join("shader.toml"), &Limits::default()).unwrap();
    assert_eq!(first.hash, same.hash);
    write("a.wgsl", &EFFECT.replace("1.0)", "0.5)"));
    let changed = ShaderPackage::load(root.path(), &Limits::default()).unwrap();
    assert_ne!(first.hash, changed.hash);
    std::fs::remove_file(root.path().join("a.wgsl")).unwrap();
    assert!(problems(ShaderPackage::load(root.path(), &Limits::default())).starts_with("a.wgsl: "));
}

#[test]
fn presets_and_less_motion_are_layered_over_the_defaults() {
    let package = bmux_render_shaders::builtin::load("crt").unwrap().unwrap();
    let parameters = &package.manifest.parameters;
    let own = BTreeMap::from([("curvature".to_owned(), RawValue::Number(0.0))]);
    let (values, problems) = package.values(Some("amber"), &own, false);
    assert!(problems.is_empty());
    assert_eq!(
        values.by_name(parameters, "monochrome"),
        Some(Value::Float(1.0))
    );
    assert_eq!(
        values.by_name(parameters, "curvature"),
        Some(Value::Float(0.0))
    );
    assert_eq!(
        values.by_name(parameters, "flicker"),
        Some(Value::Float(0.08))
    );
    let (values, _) = package.values(Some("amber"), &own, true);
    assert_eq!(
        values.by_name(parameters, "flicker"),
        Some(Value::Float(0.0))
    );
    let (_, problems) = package.values(Some("teal"), &own, false);
    assert_eq!(problems, ["there is no preset `teal`"]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Whatever is in a file, loading it ends with a shader or with a message.
    #[test]
    fn no_source_breaks_the_loader(
        source in prop::collection::vec(
            prop::sample::select(vec![
                "void mainImage(out vec4 c, in vec2 p) {", "}", "{", "(", ")", "[", "]", ";", ",",
                "vec4", "vec2", "float", "x", "c", "p", "=", "+", "-", "*", "/", "1", "0.5", "for",
                "if", "else", "return", "texture2D", "texture", "sampler2D", "iChannel0", "iTime",
                "uniform", "#define", "#if", "#endif", "#version", "\n", " ", "x(a)", "switch",
                "case", "default:", "break", "/*", "*/", "//", "\\\n", "é", ".", "?", ":", "const",
                "struct", "c = vec4(1.0);", "fn effect(pixel: FxPixel) -> vec4<f32> {", "var", "let",
            ]),
            0..60,
        ),
        glsl in any::<bool>(),
    ) {
        let source = source.join(" ");
        let _ = single(if glsl { "a.glsl" } else { "a.wgsl" }, &source);
    }

    #[test]
    fn no_manifest_breaks_the_loader(text in "(\\[\\[(pass|parameter|asset|feedback|warp)\\]\\]\n|(name|type|kind|source|default|min|max|scale|size|noise|inputs|when|output) = (\"[a-z./]{0,8}\"|[0-9.-]{1,6}|\\[[0-9, ]{0,8}\\])\n){0,12}") {
        let _ = load(&[("shader.toml", &format!("{HEAD}{text}")), ("a.wgsl", EFFECT)]);
    }
}

#[test]
fn a_single_file_need_not_name_its_only_pass() {
    let source = format!("//! [shader]\n//! name = \"tint\"\n\n{EFFECT}");
    let package =
        ShaderPackage::from_source("a.wgsl", source.into(), Origin::Memory, &Limits::default())
            .unwrap();
    assert_eq!(package.manifest.name, "tint");
    assert_eq!(package.manifest.passes.len(), 1);
    assert_eq!(package.manifest.passes[0].source, "a.wgsl");
}
