use bmux_terminal_grid::{Color, Style, StylePalette};
use std::hint::black_box;

fn styles(n: usize) -> Vec<Style> {
    (0..n)
        .map(|i| Style {
            fg: Some(Color::Rgb {
                r: 0,
                g: i.to_be_bytes()[size_of::<usize>() - 2],
                b: i.to_be_bytes()[size_of::<usize>() - 1],
            }),
            ..Style::default()
        })
        .collect()
}

pub(super) fn batch(keys: &[Style], hits: bool) {
    let mut palette = StylePalette::default();
    for style in keys
        .iter()
        .cycle()
        .take(if hits { 4096 } else { keys.len() })
    {
        black_box(palette.intern(*black_box(style)));
    }
    black_box(palette);
}

pub(super) fn fixture(name: &str) -> (Vec<Style>, bool) {
    match name {
        "tiny" => (styles(4), true),
        "indexed" => (styles(64), true),
        "churn" => (styles(4096), false),
        "repeat" => (styles(1), true),
        "conflict" => {
            let mut keys = styles(8192);
            for key in &mut keys {
                if let Some(Color::Rgb { r, g, b }) = &mut key.fg {
                    (*r, *g, *b) = (*g, *b, 0);
                }
            }
            keys.extend_from_within(..);
            keys[8192..].reverse();
            (keys, false)
        }
        _ => panic!("unknown palette workload"),
    }
}
