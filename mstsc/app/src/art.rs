//! The shell's artwork, drawn as vector paths so that it needs no bitmap resources.
//!
//! Every glyph is an original drawing in a small coordinate space and is scaled by a viewbox.

use rustolonia::{Canvas, Color, El, Ellipse, Paint, Path, PathIcon, Stretch, Viewbox, color};

const GLYPH_SPACE: f64 = 64.0;

fn solid(color: Color) -> Paint {
    Paint::Solid(color.into())
}

fn shape(data: &'static str, fill: Option<Color>, stroke: Option<Color>, thickness: f64) -> El<Path> {
    let path = Path::el().data(data).stretch(Stretch::None);
    let path = match fill {
        Some(fill) => path.fill(solid(fill)),
        None => path,
    };
    match stroke {
        Some(stroke) => path.stroke(solid(stroke)).stroke_thickness(thickness),
        None => path,
    }
}

fn scaled(canvas: El<Canvas>, size: f64) -> El<Viewbox> {
    Viewbox::el()
        .width(size)
        .height(size)
        .stretch(Stretch::Uniform)
        .child(canvas.width(GLYPH_SPACE).height(GLYPH_SPACE))
}

/// A desktop monitor with a pair of opposing arrows on its screen.
pub(crate) fn remote_monitor(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M26,42 H38 L41,53 H23 Z M16,53 H48 V58 H16 Z",
            Some(color!("#6B7C93")),
            None,
            0.0,
        ))
        .child(shape(
            "M8,6 H56 A3,3 0 0 1 59,9 V41 A3,3 0 0 1 56,44 H8 A3,3 0 0 1 5,41 V9 A3,3 0 0 1 8,6 Z",
            Some(color!("#2F5C9E")),
            None,
            0.0,
        ))
        .child(shape("M10,11 H54 V39 H10 Z", Some(color!("#8CC4F2")), None, 0.0))
        .child(shape(
            "M10,11 H54 V22 C40,26 24,24 10,28 Z",
            Some(color!("#C9E4FA")),
            None,
            0.0,
        ))
        .child(shape(
            "M19,21 H40 M35,16 L41,21 L35,26 M45,31 H24 M29,26 L23,31 L29,36",
            None,
            Some(color!("#1F7A3D")),
            3.0,
        ));
    scaled(canvas, size)
}

/// A folder, used for saved connections.
pub(crate) fn folder(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M6,14 H26 L31,20 H58 V52 H6 Z",
            Some(color!("#E3B341")),
            Some(color!("#B8892A")),
            1.5,
        ))
        .child(shape("M6,26 H58 V52 H6 Z", Some(color!("#F5D36B")), None, 0.0));
    scaled(canvas, size)
}

/// A speaker with sound waves.
pub(crate) fn speaker(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M10,24 H22 L36,12 V52 L22,40 H10 Z",
            Some(color!("#5B6B80")),
            None,
            0.0,
        ))
        .child(shape(
            "M42,22 C47,28 47,36 42,42 M48,14 C57,24 57,40 48,50",
            None,
            Some(color!("#2F5C9E")),
            3.0,
        ));
    scaled(canvas, size)
}

/// A keyboard.
pub(crate) fn keyboard(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M4,18 H60 V46 H4 Z",
            Some(color!("#C9D3DF")),
            Some(color!("#5B6B80")),
            2.0,
        ))
        .child(shape(
            "M10,24 H14 V28 H10 Z M18,24 H22 V28 H18 Z M26,24 H30 V28 H26 Z M34,24 H38 V28 H34 Z M42,24 H46 V28 H42 Z M50,24 H54 V28 H50 Z M10,32 H14 V36 H10 Z M18,32 H22 V36 H18 Z M26,32 H30 V36 H26 Z M34,32 H38 V36 H34 Z M42,32 H46 V36 H42 Z M50,32 H54 V36 H50 Z M18,40 H46 V43 H18 Z",
            Some(color!("#5B6B80")),
            None,
            0.0,
        ));
    scaled(canvas, size)
}

/// A printer and a drive, for local devices.
pub(crate) fn devices(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M16,8 H44 V22 H16 Z",
            Some(color!("#FFFFFF")),
            Some(color!("#5B6B80")),
            2.0,
        ))
        .child(shape(
            "M6,22 H58 V46 H6 Z",
            Some(color!("#C9D3DF")),
            Some(color!("#5B6B80")),
            2.0,
        ))
        .child(shape(
            "M16,38 H48 V56 H16 Z",
            Some(color!("#FFFFFF")),
            Some(color!("#5B6B80")),
            2.0,
        ))
        .child(shape("M12,28 H18 V31 H12 Z", Some(color!("#2F5C9E")), None, 0.0));
    scaled(canvas, size)
}

/// A gauge, for performance.
pub(crate) fn gauge(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M6,46 A26,26 0 0 1 58,46 Z",
            Some(color!("#DCE6F2")),
            Some(color!("#5B6B80")),
            2.0,
        ))
        .child(shape("M32,46 L46,24", None, Some(color!("#C0392B")), 3.5))
        .child(shape(
            "M28,46 A4,4 0 1 0 36,46 A4,4 0 1 0 28,46 Z",
            Some(color!("#5B6B80")),
            None,
            0.0,
        ));
    scaled(canvas, size)
}

/// A shield with a check mark, for authentication.
pub(crate) fn shield(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M32,6 L54,14 V32 C54,44 44,54 32,58 C20,54 10,44 10,32 V14 Z",
            Some(color!("#2F5C9E")),
            None,
            0.0,
        ))
        .child(shape("M21,32 L29,40 L44,22", None, Some(color!("#FFFFFF")), 4.0));
    scaled(canvas, size)
}

/// Three linked nodes, for gateways.
pub(crate) fn network(size: f64) -> El<Viewbox> {
    let canvas = Canvas::el()
        .child(shape(
            "M32,18 L14,46 M32,18 L50,46 M14,46 H50",
            None,
            Some(color!("#5B6B80")),
            3.0,
        ))
        .child(shape(
            "M24,8 H40 V26 H24 Z M6,40 H22 V56 H6 Z M42,40 H58 V56 H42 Z",
            Some(color!("#2F5C9E")),
            None,
            0.0,
        ));
    scaled(canvas, size)
}

/// The round chevron button that shows or hides the options; `up` points the chevron up.
pub(crate) fn options_chevron(up: bool) -> El<Canvas> {
    let chevron = if up {
        "M4.5,10 L8,6.5 L11.5,10"
    } else {
        "M4.5,6 L8,9.5 L11.5,6"
    };
    Canvas::el()
        .width(16.0)
        .height(16.0)
        .child(
            Ellipse::el()
                .width(16.0)
                .height(16.0)
                .fill(solid(color!("#3C78B5")))
                .stroke(solid(color!("#2B5A8C")))
                .stroke_thickness(1.0),
        )
        .child(shape(chevron, None, Some(color!("#FFFFFF")), 1.8))
}

/// Glyphs for the connection bar, drawn in a 12 by 12 box.
#[derive(Clone, Copy)]
pub(crate) enum BarGlyph {
    Pin,
    Unpin,
    Minimize,
    Restore,
    Close,
}

fn bar_shape(data: &'static str, left: f64, top: f64, width: f64, height: f64) -> El<PathIcon> {
    PathIcon::el()
        .data(data)
        .canvas_left(left)
        .canvas_top(top)
        .width(width)
        .height(height)
}

pub(crate) fn bar_glyph(glyph: BarGlyph) -> El<Canvas> {
    // Filled outlines inherit the button's interaction colors through PathIcon.Foreground.
    let canvas = Canvas::el().width(12.0).height(12.0);
    match glyph {
        BarGlyph::Pin | BarGlyph::Unpin => {
            let head = match glyph {
                BarGlyph::Pin => {
                    "F1 M2.8485,0 L10.0485,0 L10.0485,4.3515 L12.8971,7.2 L0,7.2 L2.8485,4.3515 Z M4.0485,4.8485 L2.8971,6 L10,6 L8.8485,4.8485 L8.8485,1.2 L4.0485,1.2 Z"
                }
                _ => "M2.8485,0 L10.0485,0 L10.0485,4.3515 L12.8971,7.2 L0,7.2 L2.8485,4.3515 Z",
            };
            canvas
                .child(bar_shape(head, -0.4485, 0.4, 12.8971, 7.2))
                .child(bar_shape("M0,0 H1.2 V4 H0 Z", 5.4, 7.0, 1.2, 4.0))
        }
        BarGlyph::Minimize => canvas.child(bar_shape("M0,0 H9 V1.4 H0 Z", 1.5, 8.8, 9.0, 1.4)),
        BarGlyph::Restore => canvas
            .child(bar_shape(
                "F1 M0,0 H8.2 V8.2 H0 Z M1.2,7 H7 V1.2 H1.2 Z",
                0.9,
                2.9,
                8.2,
                8.2,
            ))
            .child(bar_shape(
                "M0,2.6 V0 H8.2 V8.2 H5.6 V7 H7 V1.2 H1.2 V2.6 Z",
                2.9,
                0.9,
                8.2,
                8.2,
            )),
        BarGlyph::Close => canvas
            .child(bar_shape(
                "M0.9899,0 L8.9899,8 L8,8.9899 L0,0.9899 Z",
                1.505,
                1.505,
                8.9899,
                8.9899,
            ))
            .child(bar_shape(
                "M8.9899,0.9899 L0.9899,8.9899 L0,8 L8,0 Z",
                1.505,
                1.505,
                8.9899,
                8.9899,
            )),
    }
}

pub(crate) fn quality_glyph(scope: &rustolonia::AppScope, level: rustolonia::Memo<u32>) -> El<Canvas> {
    let mut canvas = Canvas::el().width(12.0).height(12.0);
    for index in 0..4u32 {
        let height = 3.0 + f64::from(index) * 2.5;
        canvas = canvas.child(
            PathIcon::el()
                .data(format!("M0,0 H2 V{height} H0 Z"))
                .width(2.0)
                .height(height)
                .canvas_left(f64::from(index) * 3.0)
                .canvas_top(12.0 - height)
                .opacity(scope.memo(move || if index < level.get() { 1.0 } else { 0.2 })),
        );
    }
    canvas
}
