//! A visual audit gallery: every component's representative scenes and every showcase scene,
//! painted at 80x24, 120x40 and 200x60 in several themes, written as plain text, ANSI-styled
//! text and colour HTML so a person (or an agent) can look at them.
//!
//! It checks nothing and is ignored by default. Run it with
//!
//! ```sh
//! cargo test -p bmux_tui_components --features all --test visual_audit -- --ignored
//! ```
//!
//! Frames go under `$BMUX_VISUAL_AUDIT_DIR` (default `/tmp/bmux-visual-audit`):
//! `{theme}/{width}x{height}/{scene}.{txt,ansi,html}`, plus one sheet per scene and size
//! (`sheets/{scene}-{width}x{height}.html`, every theme side by side) and an `index.html`.
//! The HTML draws every cell as a fixed-width box with its resolved colours (palette colours
//! by their xterm values, the terminal's default colours by the theme's terminal profile), so
//! colour, contrast and alignment can be judged without a terminal. A headless browser turns
//! a sheet into an image, for example
//! `chrome --headless --screenshot=sheet.png --window-size=1800,1200 sheet.html`.
#![cfg(feature = "all")]

// The showcase scenes are shared with their examples, which use more of them than the audit.
#[allow(dead_code)]
#[path = "../examples/cache_showcase/scene.rs"]
mod cache_scene;
#[allow(dead_code)]
#[path = "../examples/picture_stamp/scene.rs"]
mod picture_stamp_scene;
#[allow(dead_code)]
#[path = "../examples/plane_large/scene.rs"]
mod plane_large_scene;
#[allow(dead_code)]
#[path = "../examples/plane_showcase/scene.rs"]
mod plane_showcase_scene;
#[allow(dead_code)]
#[path = "../examples/resample_showcase/scene.rs"]
mod resample_scene;
#[allow(dead_code)]
#[path = "../examples/showcase_support/mod.rs"]
mod support;
#[allow(dead_code)]
#[path = "../examples/world_showcase/scene.rs"]
mod world_scene;

#[path = "visual_audit/scenes.rs"]
mod scenes;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::theme::{ComponentTheme, ComponentThemeSeed};

/// The sizes every scene is painted at.
const SIZES: [(u16, u16); 3] = [(80, 24), (120, 40), (200, 60)];

/// One look a scene is painted in: a component theme (or none: every component's own default
/// styles) and the terminal's default colours it is shown on.
#[derive(Clone, Copy)]
pub struct Look {
    /// The look's name, a directory name.
    pub name: &'static str,
    /// The theme components are styled with; `None` keeps each component's defaults.
    pub theme: Option<ComponentTheme>,
    /// The terminal's default foreground.
    pub default_fg: Rgb,
    /// The terminal's default background.
    pub default_bg: Rgb,
}

impl Look {
    /// The theme to style with, or the BMUX default theme for scenes that need one.
    #[must_use]
    pub fn theme_or_default(&self) -> ComponentTheme {
        self.theme.unwrap_or_default()
    }
}

const DARK_TERMINAL: (Rgb, Rgb) = (Rgb::new(0xd4, 0xd4, 0xd8), Rgb::new(0x18, 0x18, 0x1b));
const LIGHT_TERMINAL: (Rgb, Rgb) = (Rgb::new(0x18, 0x18, 0x1b), Rgb::new(0xfa, 0xfa, 0xfa));

/// A high-contrast theme derived from pure black and white with saturated hues.
fn high_contrast() -> ComponentTheme {
    ComponentTheme::derive(ComponentThemeSeed {
        background: Rgb::new(0, 0, 0),
        foreground: Rgb::new(255, 255, 255),
        accent: Rgb::new(255, 215, 0),
        info: Rgb::new(0, 215, 255),
        success: Rgb::new(0, 255, 120),
        warning: Rgb::new(255, 200, 0),
        error: Rgb::new(255, 90, 90),
    })
}

fn looks() -> Vec<Look> {
    vec![
        Look {
            name: "defaults",
            theme: None,
            default_fg: DARK_TERMINAL.0,
            default_bg: DARK_TERMINAL.1,
        },
        Look {
            name: "dark",
            theme: Some(ComponentTheme::opaque_dark()),
            default_fg: DARK_TERMINAL.0,
            default_bg: DARK_TERMINAL.1,
        },
        Look {
            name: "light",
            theme: Some(ComponentTheme::opaque_light()),
            default_fg: LIGHT_TERMINAL.0,
            default_bg: LIGHT_TERMINAL.1,
        },
        Look {
            name: "high-contrast",
            theme: Some(high_contrast()),
            default_fg: Rgb::new(255, 255, 255),
            default_bg: Rgb::new(0, 0, 0),
        },
        Look {
            name: "terminal-light",
            theme: Some(ComponentTheme::terminal_default()),
            default_fg: LIGHT_TERMINAL.0,
            default_bg: LIGHT_TERMINAL.1,
        },
    ]
}

/// A scene: paints into the area it is given, in a look.
pub type Paint = fn(&mut PaintCx<'_, '_>, Rect, &Look);

/// A scene of a showcase example: its own palette, so painted in one look only.
pub type ShowcasePaint = fn(&mut PaintCx<'_, '_>, Rect);

fn output_dir() -> PathBuf {
    std::env::var_os("BMUX_VISUAL_AUDIT_DIR")
        .map_or_else(|| PathBuf::from("/tmp/bmux-visual-audit"), PathBuf::from)
}

#[test]
#[ignore = "writes a visual gallery for people to look at; checks nothing"]
fn visual_audit() {
    let root = output_dir();
    let looks = looks();
    let mut sheets: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for &(width, height) in &SIZES {
        let area = Rect::new(0, 0, width, height);
        for (name, paint) in scenes::component_scenes() {
            let mut cells = Vec::new();
            for look in &looks {
                let buffer = render(area, |cx| paint(cx, area, look));
                let html = write_frame(&root, look, name, &buffer);
                cells.push((look.name.to_owned(), html));
            }
            sheets.insert(format!("{name}-{width}x{height}"), cells);
        }
        let showcase = Look {
            name: "showcase",
            theme: None,
            default_fg: DARK_TERMINAL.0,
            default_bg: DARK_TERMINAL.1,
        };
        for (name, paint) in scenes::showcase_scenes() {
            let buffer = render(area, |cx| paint(cx, area));
            let html = write_frame(&root, &showcase, name, &buffer);
            sheets.insert(
                format!("{name}-{width}x{height}"),
                vec![("showcase".to_owned(), html)],
            );
        }
    }
    let sheet_dir = root.join("sheets");
    std::fs::create_dir_all(&sheet_dir).expect("sheet directory");
    let mut index =
        String::from("<!doctype html><meta charset=utf-8><title>bmux visual audit</title><ul>");
    for (sheet, frames) in &sheets {
        let mut page = page_head(sheet);
        page.push_str("<div class=sheet>");
        for (look, html) in frames {
            let _ = write!(
                page,
                "<figure><figcaption>{look}</figcaption>{html}</figure>"
            );
        }
        page.push_str("</div></body></html>");
        std::fs::write(sheet_dir.join(format!("{sheet}.html")), page).expect("sheet");
        let _ = write!(index, "<li><a href='sheets/{sheet}.html'>{sheet}</a>");
    }
    index.push_str("</ul>");
    std::fs::write(root.join("index.html"), index).expect("index");
    eprintln!("visual audit written to {}", root.display());
}

fn render(area: Rect, paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> Buffer {
    let mut buffer = Buffer::empty(area);
    {
        let mut frame = Frame::new(&mut buffer);
        paint(&mut PaintCx::new(&mut frame));
    }
    buffer
}

/// Write one frame's text, ANSI and HTML files; return its HTML fragment.
fn write_frame(root: &Path, look: &Look, scene: &str, buffer: &Buffer) -> String {
    let area = buffer.area();
    let dir = root
        .join(look.name)
        .join(format!("{}x{}", area.width, area.height));
    std::fs::create_dir_all(&dir).expect("frame directory");
    std::fs::write(dir.join(format!("{scene}.txt")), plain_text(buffer)).expect("text");
    std::fs::write(dir.join(format!("{scene}.ansi")), ansi_text(buffer)).expect("ansi");
    let fragment = html_fragment(buffer, look);
    let mut page = page_head(scene);
    page.push_str(&fragment);
    page.push_str("</body></html>");
    std::fs::write(dir.join(format!("{scene}.html")), page).expect("html");
    fragment
}

fn cells(buffer: &Buffer) -> impl Iterator<Item = (u16, u16, String, Style, bool)> + '_ {
    let area = buffer.area();
    (area.y..area.bottom()).flat_map(move |y| {
        (area.x..area.right()).filter_map(move |x| {
            let cell = buffer.get(Point::new(x, y))?;
            if cell.is_wide_continuation() {
                return None;
            }
            Some((x, y, cell.symbol.to_string(), cell.style, cell.width() > 1))
        })
    })
}

fn plain_text(buffer: &Buffer) -> String {
    let area = buffer.area();
    let mut out = String::new();
    for y in area.y..area.bottom() {
        out.push_str(buffer.row_symbols(y).unwrap_or_default().trim_end());
        out.push('\n');
    }
    out
}

fn sgr_color(out: &mut String, color: Option<Color>, foreground: bool) {
    let base = if foreground { 38 } else { 48 };
    match color {
        None | Some(Color::Default) => {
            let _ = write!(out, ";{}", base + 1);
        }
        Some(Color::Rgb(r, g, b)) => {
            let _ = write!(out, ";{base};2;{r};{g};{b}");
        }
        Some(Color::Indexed(index)) => {
            let _ = write!(out, ";{base};5;{index}");
        }
        Some(named) => {
            let index = Color::ANSI_16
                .iter()
                .position(|ansi| *ansi == named)
                .unwrap_or(0);
            let _ = write!(out, ";{base};5;{index}");
        }
    }
}

fn ansi_text(buffer: &Buffer) -> String {
    let mut out = String::new();
    let mut last_row = None;
    let mut last_style = None;
    for (_, y, symbol, style, _) in cells(buffer) {
        if last_row != Some(y) {
            if last_row.is_some() {
                out.push_str("\x1b[0m\n");
            }
            last_row = Some(y);
            last_style = None;
        }
        if last_style != Some(style) {
            out.push_str("\x1b[0");
            for (flag, code) in [
                (Modifier::BOLD, 1),
                (Modifier::DIM, 2),
                (Modifier::ITALIC, 3),
                (Modifier::UNDERLINE, 4),
                (Modifier::REVERSED, 7),
                (Modifier::CROSSED_OUT, 9),
            ] {
                if style.modifiers.contains(flag) {
                    let _ = write!(out, ";{code}");
                }
            }
            sgr_color(&mut out, style.fg, true);
            sgr_color(&mut out, style.bg, false);
            out.push('m');
            last_style = Some(style);
        }
        out.push_str(if symbol.is_empty() { " " } else { &symbol });
    }
    out.push_str("\x1b[0m\n");
    out
}

fn page_head(title: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>{title}</title><style>\
         body{{background:#777;margin:8px;font:12px/1 Menlo,monospace}}\
         .sheet{{display:flex;flex-wrap:wrap;gap:10px;align-items:flex-start}}\
         figure{{margin:0}}figcaption{{color:#fff;font:bold 12px sans-serif;margin:2px 0}}\
         .f{{display:inline-block;font:13px/16px Menlo,monospace;white-space:pre}}\
         .r{{display:block;height:16px}}\
         .r i{{display:inline-block;width:8px;height:16px;overflow:visible;font-style:normal;\
         text-align:center;vertical-align:top}}\
         .r i.w{{width:16px}}\
         </style></head><body>"
    )
}

/// A colour as the terminal shows it: palette colours by their xterm values, the default
/// colours by the look's terminal profile.
fn resolve(color: Option<Color>, default: Rgb) -> Rgb {
    color.and_then(Color::approximate_rgb).unwrap_or(default)
}

fn hex(rgb: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b)
}

fn cell_css(style: Style, look: &Look) -> String {
    let mut fg = resolve(style.fg, look.default_fg);
    let mut bg = resolve(style.bg, look.default_bg);
    if style.modifiers.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if style.modifiers.contains(Modifier::DIM) {
        fg = bmux_color::mix(fg, bg, 0.45);
    }
    if style.modifiers.contains(Modifier::HIDDEN) {
        fg = bg;
    }
    let mut css = format!("color:{};background:{}", hex(fg), hex(bg));
    if style.modifiers.contains(Modifier::BOLD) {
        css.push_str(";font-weight:bold");
    }
    if style.modifiers.contains(Modifier::ITALIC) {
        css.push_str(";font-style:italic");
    }
    let underline = !style
        .modifiers
        .intersection(Modifier::UNDERLINE | Modifier::UNDERLINE_STYLES)
        .is_empty();
    let crossed = style.modifiers.contains(Modifier::CROSSED_OUT);
    if underline || crossed {
        css.push_str(";text-decoration:");
        if underline {
            css.push_str(" underline");
        }
        if crossed {
            css.push_str(" line-through");
        }
        if let Some(color) = style.underline_color {
            let _ = write!(css, " {}", hex(resolve(Some(color), fg)));
        }
    }
    css
}

fn escape(symbol: &str) -> String {
    match symbol {
        "" | " " => "&nbsp;".to_owned(),
        "<" => "&lt;".to_owned(),
        ">" => "&gt;".to_owned(),
        "&" => "&amp;".to_owned(),
        other => other.to_owned(),
    }
}

fn html_fragment(buffer: &Buffer, look: &Look) -> String {
    let mut classes: BTreeMap<String, usize> = BTreeMap::new();
    let mut body = String::new();
    let mut last_row = None;
    for (_, y, symbol, style, wide) in cells(buffer) {
        if last_row != Some(y) {
            if last_row.is_some() {
                body.push_str("</span>");
            }
            body.push_str("<span class=r>");
            last_row = Some(y);
        }
        let css = cell_css(style, look);
        let next = classes.len();
        let class = *classes.entry(css).or_insert(next);
        let wide = if wide { " w" } else { "" };
        let _ = write!(body, "<i class='s{class}{wide}'>{}</i>", escape(&symbol));
    }
    body.push_str("</span>");
    // Class names are unique per fragment so several fragments share one page.
    let prefix = format!("f{}", fragment_id());
    let mut style = String::from("<style>");
    for (css, class) in &classes {
        let _ = write!(style, ".{prefix} .s{class}{{{css}}}");
    }
    style.push_str("</style>");
    format!("{style}<div class='f {prefix}'>{body}</div>")
}

fn fragment_id() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
