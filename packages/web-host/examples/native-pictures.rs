//! Native picture draws served to a browser (F7 of `docs/development/plane-foundation-plan.md`).
//!
//! A card is drawn through an animated projection (scaled, rotated, then tilted in
//! perspective) over a field of cells. The frame authority below applies what the subscribed
//! viewers declared (`BrowserPublisher::picture_capabilities`) to its `PresentationState`, so a
//! browser that subscribes with presentation version 2 draws the card at pixel resolution
//! through CSS `matrix3d`, while a cells-only viewer (version 1, or `?delivery=frame` in an old
//! build) shows the resampled fallback cells.
//!
//! ```text
//! nix develop -c bash scripts/build-web-renderer.sh
//! nix develop -c cargo run -p bmux_web_host --features presentation --example native-pictures
//! ```
//!
//! then open the printed URL. Arguments (optional): the absolute browser asset directory
//! (default: this checkout's `target/web-assets`) and the port (default 8080).

#[cfg(not(feature = "presentation"))]
fn main() {
    eprintln!("native-pictures requires --features presentation");
    std::process::exit(2);
}

#[cfg(feature = "presentation")]
fn main() -> bmux_error::Result<()> {
    demo::run()
}

#[cfg(feature = "presentation")]
mod demo {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use bmux_error::{Context, Result, ensure};
    use bmux_tui::damage::Damage;
    use bmux_tui::geometry::Rect;
    use bmux_tui::hit::HitRegion;
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::picture::{Picture, PictureRecording};
    use bmux_tui::presentation::PresentationState;
    use bmux_tui::projection::{Projection, Quad};
    use bmux_tui::style::{Color, Modifier, Style};
    use bmux_tui::text::{Line, Span};
    use bmux_web_host::{BrowserPublisher, HostConfig, snapshot_feed};

    const AREA: Rect = Rect::new(0, 0, 100, 32);
    const CARD: Rect = Rect::new(0, 0, 30, 10);
    const FRAME: Duration = Duration::from_millis(66);

    fn styled(text: impl Into<String>, style: Style) -> Line {
        Line::from_spans(vec![Span::styled(text, style)])
    }

    fn card() -> Result<Picture> {
        PictureRecording::new(CARD)
            .record(|cx| {
                let body = Style::new().fg(Color::White).bg(Color::Rgb(30, 60, 140));
                cx.fill(LocalRect::new(0, 0, 30, 10), " ", body);
                cx.fill(
                    LocalRect::new(0, 0, 30, 1),
                    " ",
                    Style::new().bg(Color::Rgb(240, 180, 40)),
                );
                cx.write_line(
                    LocalRect::new(2, 0, 26, 1),
                    &styled(
                        "Native picture",
                        Style::new()
                            .fg(Color::Black)
                            .bg(Color::Rgb(240, 180, 40))
                            .add_modifier(Modifier::BOLD),
                    ),
                );
                for (row, text) in [
                    "Drawn by the browser",
                    "through CSS matrix3d,",
                    "over its fallback cells.",
                    "",
                    "Clicks still resolve",
                    "through the cells.",
                ]
                .iter()
                .enumerate()
                {
                    let row = u16::try_from(row).unwrap_or(0);
                    cx.write_line(
                        LocalRect::new(2, 2 + i64::from(row), 26, 1),
                        &styled(*text, body),
                    );
                }
                cx.push_hit(HitRegion::new("card", CARD));
            })
            .context("record the card")
    }

    /// The card's projection at time `t` seconds: a cycle through scale, rotation and tilt.
    fn projection(t: f64) -> Result<Projection> {
        let phase = (t / 4.0) % 3.0;
        let wave = (t * 1.3).sin();
        let projection = if phase < 1.0 {
            Projection::scale_about(1.25 + 0.35 * wave, [15.0, 5.0])
                .and_then(|scale| scale.then(&Projection::translate(35.0, 11.0)?))
        } else if phase < 2.0 {
            Projection::rotate(0.35 * wave)
                .and_then(|rotate| rotate.then(&Projection::translate(36.0, 10.0)?))
        } else {
            let tilt = 4.0 * wave;
            Projection::quad_to_quad(
                Quad::from_cell_rect(CARD),
                Quad {
                    corners: [
                        [30.0, 6.0 + tilt],
                        [72.0, 6.0 - tilt],
                        [74.0, 26.0 + tilt],
                        [28.0, 26.0 - tilt],
                    ],
                },
            )
        };
        projection.context("project the card")
    }

    fn paint(card: &Picture, projection: &Projection, cx: &mut PaintCx<'_, '_>) {
        let dim = Style::new().fg(Color::Rgb(90, 90, 110));
        for row in 0..AREA.height {
            let text: String = (0..AREA.width)
                .map(|column| if (column + row) % 4 == 0 { '+' } else { '.' })
                .collect();
            cx.write_line(
                LocalRect::new(0, i64::from(row), AREA.width, 1),
                &styled(text, dim),
            );
        }
        cx.write_line(
            LocalRect::new(2, 1, 60, 1),
            &styled(
                "bmux web host: native pictures (presentation version 2)",
                Style::new().fg(Color::Rgb(200, 200, 220)),
            ),
        );
        // A projection outside the draw's limits is left out of this frame.
        let _ = cx.draw_picture_projected(card, projection);
    }

    pub fn run() -> Result<()> {
        let mut args = std::env::args_os().skip(1);
        let assets = args.next().map_or_else(
            || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/web-assets"),
            PathBuf::from,
        );
        let assets = std::fs::canonicalize(&assets).with_context(|| {
            format!(
                "browser assets not found at {}; build them with \
                 `nix develop -c bash scripts/build-web-renderer.sh`",
                assets.display()
            )
        })?;
        let port = match args.next() {
            Some(port) => port
                .to_str()
                .context("invalid port")?
                .parse()
                .context("invalid port")?,
            None => 8080,
        };
        ensure!(
            args.next().is_none(),
            "usage: native-pictures [assets] [port]"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async move {
            let (writer, feed) = snapshot_feed(16 * 1024 * 1024)?;
            let mut config = HostConfig::new(assets);
            config.port = port;
            let host = bmux_web_host::start(config, feed).await?;
            let mut publisher = BrowserPublisher::new(writer, host.view_control());
            println!("Open {}", host.bootstrap_url());
            let card = card()?;
            let mut state = PresentationState::new(AREA);
            let start = Instant::now();
            let mut declared = None;
            for revision in 1_u64.. {
                // The frame authority applies what the subscribed viewers declared.
                let capabilities = publisher.picture_capabilities();
                if declared != Some(capabilities) {
                    eprintln!("viewers declared {capabilities:?}");
                    declared = Some(capabilities);
                }
                state.set_picture_capabilities(capabilities);
                let projection = projection(start.elapsed().as_secs_f64())?;
                let prepared = state
                    .prepare(Damage::Full, |cx| paint(&card, &projection, cx))
                    .context("prepare a frame")?;
                publisher.publish_prepared("native-pictures", revision, &prepared)?;
                state
                    .present_prepared(Some(prepared), |_, _| Ok::<_, std::convert::Infallible>(()))
                    .ok();
                tokio::time::sleep(FRAME).await;
            }
            host.shutdown().await;
            Ok(())
        })
    }
}
