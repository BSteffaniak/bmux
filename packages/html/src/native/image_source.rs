//! What an `<img>` shows: its `srcset` and `src`, and the `<source>`s of the `<picture>` around
//! it (HTML 4.8.4.3).

use bmux_css::media::{Device, MediaQueryList};
use bmux_css::syntax::{Cursor, parse_component_values, preprocess};
use bmux_dom::{Dom, NodeId};

/// The image an element shows.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageSource {
    /// Its URL, as the document has it.
    pub url: String,
    /// How many of its pixels are a CSS pixel of its natural size.
    pub density: f64,
}

/// What a candidate of a `srcset` says of itself.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Descriptor {
    /// Its width in its pixels.
    Width(f64),
    Density(f64),
}

/// The types of images that can be shown.
const TYPES: [&str; 8] = [
    "image/png",
    "image/apng",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
    "image/bmp",
    "image/svg+xml",
];

/// The image that `img` shows on `device`, if it names one.
pub fn image_source(dom: &Dom, img: NodeId, device: &Device) -> Option<ImageSource> {
    let given = |node: NodeId, name: &str| {
        dom.get_attribute(node, name)
            .filter(|value| !value.trim().is_empty())
    };
    let picture = dom
        .parent(img)
        .filter(|&parent| dom.is_html_element(parent, "picture"));
    if let Some(picture) = picture {
        for source in dom.children(picture).take_while(|&child| child != img) {
            if !dom.is_html_element(source, "source") {
                continue;
            }
            let Some(srcset) = given(source, "srcset") else {
                continue;
            };
            let is_known = given(source, "type").is_none_or(|kind| {
                let kind = kind.split(';').next().unwrap_or_default().trim();
                TYPES.iter().any(|known| known.eq_ignore_ascii_case(kind))
            });
            let fits = || {
                given(source, "media")
                    .is_none_or(|media| MediaQueryList::parse_str(&media).matches(device))
            };
            if is_known && fits() {
                let sizes = given(source, "sizes");
                let found = choose(candidates(&srcset), None, sizes.as_deref(), device);
                if found.is_some() {
                    return found;
                }
            }
        }
    }
    let src = given(img, "src");
    match given(img, "srcset") {
        None => src.map(|url| ImageSource { url, density: 1.0 }),
        Some(srcset) => {
            let sizes = given(img, "sizes");
            choose(candidates(&srcset), src, sizes.as_deref(), device)
        }
    }
}

/// The candidates of a `srcset`.
fn candidates(srcset: &str) -> Vec<(String, Descriptor)> {
    let mut found = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return found;
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (url, after) = rest.split_at(end);
        let trimmed = url.trim_end_matches(',');
        let descriptors;
        if trimmed.len() < url.len() {
            (descriptors, rest) = ("", after);
        } else {
            (descriptors, rest) = after.split_once(',').unwrap_or((after, ""));
        }
        let mut words = descriptors.split_ascii_whitespace();
        let descriptor = match (words.next(), words.next()) {
            (None, _) => Some(Descriptor::Density(1.0)),
            (Some(word), None) => descriptor(word),
            (Some(word), Some(height)) => descriptor(word)
                .filter(|found| matches!(found, Descriptor::Width(_)) && height.ends_with('h')),
        };
        if let Some(descriptor) = descriptor {
            found.push((trimmed.to_string(), descriptor));
        }
    }
}

fn descriptor(word: &str) -> Option<Descriptor> {
    let number = |text: &str| text.parse::<f64>().ok().filter(|n| n.is_finite());
    if let Some(width) = word.strip_suffix('w') {
        return number(width).filter(|w| *w > 0.0).map(Descriptor::Width);
    }
    number(word.strip_suffix('x')?)
        .filter(|x| *x > 0.0)
        .map(Descriptor::Density)
}

/// The candidate with the fewest pixels that are enough, or else the one with the most.
fn choose(
    candidates: Vec<(String, Descriptor)>,
    src: Option<String>,
    sizes: Option<&str>,
    device: &Device,
) -> Option<ImageSource> {
    let has_widths = (candidates.iter()).any(|(_, found)| matches!(found, Descriptor::Width(_)));
    let width = if has_widths {
        source_size(sizes, device).max(1.0)
    } else {
        1.0
    };
    let mut all: Vec<ImageSource> = candidates
        .into_iter()
        .map(|(url, descriptor)| ImageSource {
            url,
            density: match descriptor {
                Descriptor::Width(pixels) => pixels / width,
                Descriptor::Density(density) => density,
            },
        })
        .collect();
    if let Some(url) = src
        && !has_widths
        && all.iter().all(|source| (source.density - 1.0).abs() > 1e-9)
    {
        all.push(ImageSource { url, density: 1.0 });
    }
    all.into_iter().reduce(|best, next| {
        // (Of two that are as good, the first.)
        let is_better = if best.density < 1.0 {
            next.density > best.density
        } else {
            next.density >= 1.0 && next.density < best.density
        };
        if is_better { next } else { best }
    })
}

/// How wide the image will be in CSS pixels, as `sizes` says; as wide as the view without it.
fn source_size(sizes: Option<&str>, device: &Device) -> f64 {
    let context = device.media_length_context();
    for size in split_sizes(sizes.unwrap_or_default()) {
        // (The length comes last, after the condition if there is one.)
        let source = preprocess(size.trim());
        let values = parse_component_values(&source);
        for start in (0..values.len()).rev() {
            let mut cursor = Cursor::new(&values[start..]);
            let Ok(length) = bmux_css::properties::values::parse_length_non_negative(&mut cursor)
            else {
                continue;
            };
            if !cursor.is_exhausted() {
                continue;
            }
            let condition = bmux_css::syntax::to_css(&values[..start]);
            if condition.trim().is_empty() || MediaQueryList::parse_str(&condition).matches(device)
            {
                return length.to_px(&context);
            }
            break;
        }
    }
    device.viewport_width
}

/// The parts of `sizes` between the commas that are in no parentheses.
fn split_sizes(sizes: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0_u32;
    sizes.split(move |c| {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(html: &str, width: f64) -> Option<(String, f64)> {
        let dom = Dom::parse_html(html.as_bytes(), super::super::parse::options(false));
        let img = dom
            .descendants(dom.document())
            .find(|&node| dom.local_name(node) == Some("img"))
            .expect("an img");
        let device = Device::with_viewport(width, 600.0);
        image_source(&dom, img, &device).map(|source| (source.url, source.density))
    }

    #[test]
    fn the_smallest_image_that_is_enough_is_shown() {
        let source = |url: &str, density| Some((url.to_string(), density));
        assert_eq!(shown("<img>", 800.0), None);
        assert_eq!(shown("<img src=a.png>", 800.0), source("a.png", 1.0));
        let densities = "<img src=a.png srcset='b.png 2x, c.png 3x'>";
        assert_eq!(shown(densities, 800.0), source("a.png", 1.0));
        assert_eq!(
            shown("<img srcset='b.png 2x,c.png 1.5x'>", 800.0),
            source("c.png", 1.5)
        );
        let widths = "<img src=a.png srcset='s.png 400w, m.png 800w, l.png 1600w' \
                      sizes='(min-width: 1000px) 50vw, calc(100vw - 20px)'>";
        assert_eq!(shown(widths, 400.0), source("s.png", 400.0 / 380.0));
        assert_eq!(shown(widths, 900.0), source("l.png", 1600.0 / 880.0));
        assert_eq!(shown(widths, 1600.0), source("m.png", 1.0));
        assert_eq!(shown(widths, 9000.0), source("l.png", 1600.0 / 4500.0));
        // Commas are parts of URLs, and what is not understood is left out.
        assert_eq!(
            shown("<img srcset='data:a,b 1x, x.png 2q, y.png'>", 800.0),
            source("data:a,b", 1.0)
        );
    }

    #[test]
    fn the_first_source_that_fits_is_shown() {
        let html = "<picture><source type=image/avif srcset=a.avif>\
                    <source media='(max-width: 500px)' srcset=small.webp type=image/webp>\
                    <source srcset='wide.webp'><img src=old.jpg></picture>";
        assert_eq!(shown(html, 400.0), Some(("small.webp".into(), 1.0)));
        assert_eq!(shown(html, 800.0), Some(("wide.webp".into(), 1.0)));
        let none = "<picture><source type=image/avif srcset=a.avif><img src=old.jpg></picture>";
        assert_eq!(shown(none, 400.0), Some(("old.jpg".into(), 1.0)));
    }
}
