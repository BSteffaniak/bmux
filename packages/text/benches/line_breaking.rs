//! Line breaking and paragraph layout throughput on a large paragraph.
//!
//! `cargo bench -p bmux_text --bench line_breaking`

use std::hint::black_box;
use std::time::{Duration, Instant};

use bmux_text::font::{FontList, MonospaceFont};
use bmux_text::layout::{InlineItem, Paragraph, ParagraphStyle, TextStyle};
use bmux_text::linebreak::{LineBreakOptions, line_breaks};

const WORDS: &str = "The quick brown fox jumps over the lazy dog; pack my box with five dozen \
liquor jugs. Sphinx of black quartz, judge my vow! Zwölf Boxkämpfer jagen Viktor quer über den \
großen Sylter Deich. 日本語のテキストも少し混ぜます。 שלום עולם and مرحبا بالعالم mixed in. ";

/// Run `f` repeatedly for about a second and return the mean time per call.
fn measure(mut f: impl FnMut()) -> Duration {
    f();
    let start = Instant::now();
    let mut runs = 0u32;
    while start.elapsed() < Duration::from_secs(1) {
        f();
        runs += 1;
    }
    start.elapsed() / runs
}

fn main() {
    let text = WORDS.repeat(400);
    println!("paragraph: {} bytes", text.len());

    let per_call = measure(|| {
        black_box(line_breaks(black_box(&text), &LineBreakOptions::default()));
    });
    #[allow(clippy::cast_precision_loss)] // Benchmark arithmetic.
    let mb_per_second = text.len() as f64 / per_call.as_secs_f64() / 1e6;
    println!("break opportunities: {per_call:?} per paragraph ({mb_per_second:.1} MB/s)");

    let font = MonospaceFont::default();
    let fonts = FontList::new(vec![&font]);
    let styles = [TextStyle::default()];
    let items = [InlineItem::Text {
        text: &text,
        style: 0,
    }];
    let prepare = measure(|| {
        black_box(Paragraph::new(
            &items,
            &styles,
            ParagraphStyle::default(),
            &fonts,
        ));
    });
    println!("prepare (shape + breaks): {prepare:?} per paragraph");

    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    for width in [300.0, 800.0] {
        let lines = paragraph.layout(width).len();
        let per_layout = measure(|| {
            black_box(paragraph.layout(black_box(width)));
        });
        #[allow(clippy::cast_precision_loss)] // Benchmark arithmetic.
        let lines_per_second = lines as f64 / per_layout.as_secs_f64();
        println!(
            "layout at {width} px: {lines} lines in {per_layout:?} ({lines_per_second:.0} lines/s)"
        );
    }
}
