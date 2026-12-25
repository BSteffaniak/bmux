//! Tests of the facade: what it chooses, and that every way in gives the same pictures.

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::capabilities::{DisplayCapabilities, TerminalGraphics};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::image::ImageContribution;
use bmux_tui::native_picture::PictureCapabilities;
use bmux_tui::paint::PaintCx;
use bmux_tui::{frame::Frame, style::Style};

use super::*;

const AREA: Rect = Rect::new(3, 2, 24, 8);
const SCREEN: Rect = Rect::new(0, 0, 60, 24);

fn camera(x: f64) -> Camera {
    Camera::new(Vec3::new(x, 3.0, 6.0), Vec3::ZERO)
}

fn cube() -> MeshRef {
    let (low, high) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    MeshRef::new(Mesh::cuboid(low, high, Rgb::new(200, 80, 40)))
}

fn framed<R>(
    display: Option<DisplayCapabilities>,
    paint: impl FnOnce(&mut PaintCx<'_, '_>) -> R,
) -> (Buffer, Vec<ImageContribution>, R) {
    let mut buffer = Buffer::empty(SCREEN);
    let mut frame = Frame::new(&mut buffer);
    frame.set_picture_capabilities(PictureCapabilities::CELLS_ONLY.with_display(display));
    let answer = paint(&mut PaintCx::new(&mut frame));
    let images = frame.images().to_vec();
    drop(frame);
    (buffer, images, answer)
}

fn window(cell: [u16; 2]) -> DisplayCapabilities {
    DisplayCapabilities::TRUE_COLOR.graphics(TerminalGraphics {
        presenter: true,
        cell: Some(cell),
        ..TerminalGraphics::default()
    })
}

fn chosen(raster: &Raster3d, about: &str) -> String {
    let report = raster.report().expect("drawn");
    report.choice(about).expect("decided").chosen.clone()
}

/// On the CPU and with these settings, whatever this machine's user configured.
fn plain() -> Raster3dBuilder {
    Raster3d::builder()
        .settings(bmux_render_policy::Settings::default())
        .backend(Backend::CPU)
}

#[test]
fn an_undeclared_display_gets_the_reference() {
    let cube = cube();
    let mut raster = Raster3d::new();
    assert!(
        raster.report().is_none(),
        "nothing is chosen before a frame"
    );
    let (painted, images, shown) = framed(None, |cx| {
        let day = Environment::DEFAULT;
        let shown = raster.paint(cx, AREA, &camera(4.0), &day, |scene, _cx| {
            assert!(scene.view().is_some());
            scene.draw(&cube, &Instance::IDENTITY);
        });
        shown.expect("drawn")
    });
    assert!(images.is_empty() && shown.image().is_none() && shown.pixels().is_none());
    assert_eq!(chosen(&raster, "output"), "half-blocks");
    let report = raster.report().expect("drawn");
    assert!(!report.backend.gpu);
    assert!(report.to_string().contains("nothing is known"), "{report}");
    // The same as the parts it is made of.
    let view = View::new(&camera(4.0), AREA.size(), 2.0).expect("a view");
    let mut rasterizer = bmux_tui_components::raster3d::Rasterizer::new();
    let mut frame = FrameBuffer::for_cells(AREA.size());
    let environment = Environment::DEFAULT;
    rasterizer.begin(&mut frame, &view, &environment);
    rasterizer.draw(&mut frame, &view, &environment, &cube, &Instance::IDENTITY);
    rasterizer.finish(&mut frame, &environment);
    let (expected, ..) = framed(None, |cx| {
        let options = bmux_tui_components::raster3d::PaintOptions::default();
        frame.paint(cx, i32::from(AREA.x), i64::from(AREA.y), &options);
    });
    assert_eq!(painted, expected);
}

/// The display is asked for each frame, and the scene once however often it is drawn.
#[test]
fn each_frame_is_drawn_for_its_display() {
    let cube = cube();
    let mut raster = plain().key("view").build().expect("valid");
    let mut recorded = 0;
    let mut paint = |raster: &mut Raster3d, display| {
        let (_, images, shown) = framed(display, |cx| {
            let day = Environment::DEFAULT;
            let shown = raster.paint(cx, AREA, &camera(4.0), &day, |scene, _cx| {
                recorded += 1;
                scene.draw(&cube, &Instance::IDENTITY);
            });
            let shown = shown.expect("drawn");
            shown.cover(cx, [Rect::new(4, 3, 5, 1)]);
            shown
        });
        (images, shown)
    };
    let (images, _) = paint(&mut raster, None);
    assert_eq!(images.len(), 0);
    let (images, shown) = paint(&mut raster, Some(window([10, 20])));
    assert_eq!(chosen(&raster, "output"), "presenter");
    let [ImageContribution::Present(image)] = &images[..] else {
        panic!("one image: {images:?}");
    };
    assert_eq!((image.key.as_str(), image.destination), ("view-0", AREA));
    let shown = shown.image().expect("an image");
    let bmux_tui::image::ImagePayload::Pixels { width, height, .. } = shown else {
        panic!("pixels");
    };
    assert_eq!([*width, *height], [24 * 8, 8 * 16]);
    let (images, _) = paint(&mut raster, None);
    assert_eq!(images.len(), 0);
    assert_eq!(recorded, 3);
}

/// Views drawn together are the views drawn alone, each with its own history, areas without
/// cells among them; a preview changes none of it.
#[test]
fn views_together_are_the_views_alone() {
    let cube = cube();
    let areas = [
        Rect::new(0, 0, 20, 8),
        Rect::new(20, 0, 0, 8),
        Rect::new(20, 0, 30, 8),
        Rect::new(0, 8, 24, 10),
        Rect::new(24, 8, 24, 10),
        Rect::new(0, 18, 24, 6),
        Rect::new(24, 18, 24, 6),
    ];
    let builder = || plain().hold(30);
    let mut alone: Vec<_> = areas
        .iter()
        .map(|_| builder().build().expect("valid"))
        .collect();
    let mut together = builder().build().expect("valid");
    let day = Environment::DEFAULT;
    for step in 0..5 {
        let at = |number: usize| {
            let number = f64::from(u32::try_from(number).expect("small"));
            camera(number.mul_add(0.5, f64::from(step).mul_add(0.05, 2.0)))
        };
        let (expected, ..) = framed(None, |cx| {
            for (number, (raster, area)) in alone.iter_mut().zip(areas).enumerate() {
                let shown = raster.paint(cx, area, &at(number), &day, |scene, _cx| {
                    scene.draw(&cube, &Instance::IDENTITY);
                });
                shown.expect("drawn");
            }
        });
        let (painted, _, shown) = framed(None, |cx| {
            let glimpse = together
                .preview()
                .draw(cx, areas[0], &at(9), &day, |scene, _cx| {
                    scene.draw(&cube, &Instance::IDENTITY);
                });
            glimpse.expect("drawn");
            let shown = together.views(cx, |views| {
                for (number, area) in areas.into_iter().enumerate() {
                    views.add(area, &at(number), &day, |scene, _cx| {
                        scene.draw(&cube, &Instance::IDENTITY);
                    });
                }
            });
            shown.expect("drawn")
        });
        assert_eq!(shown.len(), areas.len());
        assert!(shown[1].cells().is_none() && shown[2].cells().is_some());
        assert_eq!(painted, expected, "step {step}");
    }
}

#[test]
fn kept_pixels_say_what_a_cell_shows() {
    let cube = cube();
    let mut raster = plain().keep_pixels(true).build().expect("valid");
    let front = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let size = Size::new(20, 10);
    let shown = raster.render(size, &front, &Environment::DEFAULT, |scene| {
        scene.draw(&cube, &Instance::IDENTITY.tagged(7));
    });
    let shown = shown.expect("drawn");
    assert_eq!(shown.tags(10, 5), Some([7, 7]));
    assert_eq!(shown.tags(0, 0), Some([0, 0]));
    assert_eq!(shown.tags(20, 0), None);
    let depth = shown.depth(10, 5).expect("the cube");
    assert!((depth - 5.0).abs() < 1e-9, "{depth}");
    assert!(shown.depth(0, 0).is_none() && shown.depth(0, 10).is_none());
    let (painted, ..) = framed(None, |cx| {
        shown.paint_with(cx, None, |cell| {
            let near = cell.tag(0, 0) == Some(7);
            (if near { "#" } else { "." }, Style::new())
        });
    });
    let symbol = |x, y| {
        painted
            .get(Point::new(x, y))
            .expect("inside")
            .symbol
            .to_string()
    };
    assert_eq!(
        (symbol(10, 5), symbol(0, 0)),
        ("#".to_owned(), ".".to_owned())
    );
}

/// Cells made by hand of the kept pixels are those made for it: with lights, fog and effects.
#[test]
fn kept_pixels_have_the_colors_that_show() {
    let cube = cube();
    let lamp = PointLight::new(Vec3::new(2.0, 2.0, 3.0), Rgb::new(255, 40, 40), 8.0);
    let invert = Effect::pixel(|pixel| {
        let Rgb { r, g, b } = pixel.color;
        Rgb::new(255 - r, 255 - g, 255 - b)
    });
    for samples in [1, 4] {
        let builder = plain().keep_pixels(true).supersample(samples);
        let mut raster = builder.build().expect("valid");
        let size = AREA.size();
        let shown = raster.render(size, &camera(4.0), &Environment::DEFAULT, |scene| {
            scene.draw(&cube, &Instance::IDENTITY);
            scene.light(&[lamp]);
            scene.effect(&invert);
        });
        let shown = shown.expect("drawn");
        let pixels = shown.pixels().expect("kept");
        assert_eq!(pixels.pixels(), Size::new(size.width, size.height * 2));
        let (expected, ..) = framed(None, |cx| shown.paint(cx));
        let (painted, ..) = framed(None, |cx| {
            shown.paint_with(cx, None, |cell| {
                let [upper, lower] = [0, 1].map(|y| cell.color(0, y).expect("a half"));
                let below = Style::new().bg(lower.into());
                if upper == lower {
                    (" ", below)
                } else {
                    ("▀", below.fg(upper.into()))
                }
            });
        });
        assert_eq!(painted, expected, "{samples} samples");
    }
}

#[test]
fn what_cannot_be_drawn_is_refused_at_once() {
    assert!(Raster3d::builder().supersample(3).build().is_err());
    assert!(Raster3d::builder().supersample(4).build().is_ok());
}

/// A thread of its own may paint.
#[test]
fn it_can_be_sent() {
    const fn sent<T: Send>() {}
    sent::<Raster3d>();
    sent::<Shown>();
}
