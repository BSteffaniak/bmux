//! Itemization: splitting a paragraph into runs of one script, bidi level, font and style.

use core::ops::Range;

use bmux_unicode_segmentation::grapheme_indices;

use crate::font::{FontId, FontProvider, FontStyle};
use crate::props::{BracketType, Script, bidi_paired_bracket, script};

/// The styled text spans of a paragraph, as input to [`itemize`].
#[derive(Clone, Debug)]
pub struct StyleSpan<'a> {
    /// Byte range in the paragraph text. Spans must be sorted and cover the text.
    pub range: Range<usize>,
    /// A caller-defined style index carried into the runs.
    pub style: usize,
    /// The span's font fallback chain (from [`FontProvider::chain`]).
    pub fonts: &'a [FontId],
    /// Style used for system fallback.
    pub font_style: FontStyle,
}

/// One itemized run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// Byte range in the paragraph text.
    pub range: Range<usize>,
    /// Bidi embedding level.
    pub level: u8,
    /// Resolved script (never `Common`/`Inherited` unless the whole context is neutral).
    pub script: Script,
    /// The font for every cluster of the run.
    pub font: FontId,
    /// The [`StyleSpan::style`] of the run.
    pub style: usize,
}

fn cluster_script(cluster: &str) -> Script {
    cluster
        .chars()
        .map(script)
        .find(|s| !s.is_neutral())
        .unwrap_or(Script::Common)
}

/// Resolve each cluster's script: neutral clusters take the script of the enclosing paired
/// bracket's opener or the preceding text, and leading neutrals take the following script.
fn resolve_scripts(clusters: &[(usize, &str)]) -> Vec<Script> {
    let mut out: Vec<Script> = Vec::with_capacity(clusters.len());
    let mut current = Script::Common;
    let mut brackets: Vec<(char, Script)> = Vec::new();
    for &(_, cluster) in clusters {
        let mut s = cluster_script(cluster);
        let first = cluster.chars().next().unwrap_or(' ');
        if s.is_neutral() {
            s = current;
            match bidi_paired_bracket(first) {
                Some((pair, BracketType::Open)) => brackets.push((pair, current)),
                Some((_, BracketType::Close)) => {
                    if let Some(depth) = brackets.iter().rposition(|&(close, _)| close == first) {
                        s = brackets[depth].1;
                        brackets.truncate(depth);
                    }
                }
                None => {}
            }
        }
        if !s.is_neutral() {
            current = s;
        }
        out.push(s);
    }
    // Leading neutrals take the first real script.
    if let Some(first_real) = out.iter().copied().find(|s| !s.is_neutral()) {
        for s in &mut out {
            if !s.is_neutral() {
                break;
            }
            *s = first_real;
        }
    }
    out
}

/// Split `text` into runs.
///
/// `levels` holds the bidi level of every byte (see [`crate::bidi::BidiParagraphs`]); pass
/// an empty slice for all left to right. Each grapheme cluster uses the first font in its
/// span's chain that covers it; neutral clusters stay in the previous cluster's font when it
/// covers them; otherwise [`FontProvider::fallback`] is asked, and the primary font is the last
/// resort (its shaper draws `.notdef`).
#[must_use]
pub fn itemize(
    text: &str,
    levels: &[u8],
    spans: &[StyleSpan<'_>],
    provider: &dyn FontProvider,
) -> Vec<Run> {
    let clusters: Vec<(usize, &str)> = grapheme_indices(text).collect();
    let scripts = resolve_scripts(&clusters);
    let mut runs: Vec<Run> = Vec::new();
    let mut span_index = 0;
    let mut previous_font: Option<FontId> = None;
    for (k, &(start, cluster)) in clusters.iter().enumerate() {
        while span_index + 1 < spans.len() && spans[span_index].range.end <= start {
            span_index += 1;
        }
        let Some(span) = spans.get(span_index) else {
            break;
        };
        let covers = |id: FontId| cluster.chars().all(|c| provider.font(id).covers(c));
        let neutral = cluster_script(cluster).is_neutral();
        let font = previous_font
            .filter(|&f| neutral && span.fonts.contains(&f) && covers(f))
            .or_else(|| span.fonts.iter().copied().find(|&f| covers(f)))
            .or_else(|| provider.fallback(cluster, span.font_style))
            .or_else(|| span.fonts.first().copied())
            .unwrap_or(FontId(0));
        previous_font = Some(font);
        let level = levels.get(start).copied().unwrap_or(0);
        let end = start + cluster.len();
        let script = scripts[k];
        match runs.last_mut() {
            Some(run)
                if run.level == level
                    && run.script == script
                    && run.font == font
                    && run.style == span.style =>
            {
                run.range.end = end;
            }
            _ => runs.push(Run {
                range: start..end,
                level,
                script,
                font,
                style: span.style,
            }),
        }
    }
    runs
}
