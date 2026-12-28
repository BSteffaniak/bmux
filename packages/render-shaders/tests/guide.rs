//! `docs/bterm-shaders.md` says what shaders can read, and its examples work.

use std::fmt::Write as _;
use std::path::Path;

use bmux_render_shaders::{
    FrameUniforms, Limits, Origin, ShaderPackage, ThemeUniforms, UniformBlock, UniformField,
};

const BEGIN: &str = "<!-- uniforms:begin -->\n";
const END: &str = "<!-- uniforms:end -->";

/// Columns are as wide as their longest cell, as formatters leave them.
fn table(block: &str, fields: &[UniformField]) -> String {
    let heading = [
        format!("`{block}.`"),
        "GLSL".into(),
        "WGSL type".into(),
        String::new(),
    ];
    let rows: Vec<[String; 4]> = std::iter::once(heading)
        .chain(fields.iter().map(|field| {
            [
                format!("`{}`", field.wgsl),
                format!("`{}`", field.glsl),
                format!("`{}`", field.wgsl_type),
                field.about.to_owned(),
            ]
        }))
        .collect();
    let widths: [usize; 4] = std::array::from_fn(|column| {
        let cells = rows.iter().map(|row| row[column].chars().count());
        cells.max().unwrap_or(0).max(3)
    });
    let mut text = String::from("\n");
    for (index, row) in rows.iter().enumerate() {
        for (cell, width) in row.iter().zip(widths) {
            let _ = write!(text, "| {cell:width$} ");
        }
        text.push_str("|\n");
        if index == 0 {
            for width in widths {
                let _ = write!(text, "| {:-<width$} ", "");
            }
            text.push_str("|\n");
        }
    }
    text
}

fn example(guide: &str, language: &str) -> String {
    let (_, rest) = guide.split_once(&format!("```{language}\n")).unwrap();
    rest.split_once("```").unwrap().0.to_owned()
}

#[test]
fn the_guide_is_current_and_its_examples_load() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/bterm-shaders.md");
    let guide = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    let (before, rest) = guide.split_once(BEGIN).unwrap();
    let (_, after) = rest.split_once(END).unwrap();
    let current = format!(
        "{before}{BEGIN}{}{}\n{END}{after}",
        table("frame", FrameUniforms::FIELDS),
        table("theme", ThemeUniforms::FIELDS)
    );
    if std::env::var_os("BMUX_BLESS").is_some() {
        std::fs::write(&path, &current).unwrap();
    } else {
        assert!(
            guide == current,
            "update it: BMUX_BLESS=1 cargo test -p bmux_render_shaders --test guide"
        );
    }
    for (name, language) in [("example.glsl", "glsl"), ("tint.wgsl", "wgsl")] {
        ShaderPackage::from_source(
            name,
            example(&guide, language).into_bytes(),
            Origin::Memory,
            &Limits::default(),
        )
        .unwrap_or_else(|error| panic!("{language}: {error}"));
    }
}
