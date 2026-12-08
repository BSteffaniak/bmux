//! Render an HTML file in the terminal with the Blitz backend, for manual checks.
//!
//! ```sh
//! cargo run -p bmux_html_view --example render_html -- page.html [columns]
//! ```
//!
//! Relative assets resolve against the file's directory. Network requests are
//! denied. Islands show their text fallback.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use bmux_html::models::{PagePolicy, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("usage: render_html PAGE.html [COLUMNS]")?,
    );
    let cols: u16 = args.next().map_or(Ok(80), |cols| cols.parse())?;
    let source = std::fs::read_to_string(&path)?;
    let dir = path
        .canonicalize()?
        .parent()
        .map(PathBuf::from)
        .ok_or("the page has no directory")?;
    let base = format!("file://{}/", dir.display());
    let resolver = move |request: &AssetRequest| {
        let relative = request.relative_path.as_deref()?;
        if relative.split('/').any(|part| part == "..") {
            return None;
        }
        std::fs::read(dir.join(relative)).ok()
    };
    let document = HtmlEngine::blitz().with_resolver(Arc::new(resolver)).load(
        &source,
        Some(&base),
        PagePolicy::default(),
    )?;
    let snapshot = document.layout(Viewport::new(cols, 24));
    let rows = u16::try_from(snapshot.rows.max(1)).unwrap_or(u16::MAX);
    let mut buffer = Buffer::empty(Rect::new(0, 0, cols, rows));
    {
        let mut frame = Frame::new(&mut buffer);
        let state = HtmlViewState::default();
        let options = HtmlViewOptions {
            fallback_hint: Some("open in a browser to see it".to_string()),
            ..HtmlViewOptions::new("example")
        };
        PaintCx::new(&mut frame).paint_component(
            &HtmlView::new(&snapshot, &state, &options),
            Rect::new(0, 0, cols, rows),
        );
    }
    let mut stdout = std::io::stdout().lock();
    bmux_tui::ansi::write_ansi_inline_frame(&mut stdout, &buffer)?;
    writeln!(stdout)?;
    Ok(())
}
