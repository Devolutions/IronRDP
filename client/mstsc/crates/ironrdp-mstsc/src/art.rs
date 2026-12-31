//! The shell's artwork, drawn as Direct2D vector paths onto Win32 device contexts so that it needs no bitmap resources.

use core::cell::RefCell;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D1_ALPHA_MODE_IGNORE, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_FILL_MODE_ALTERNATE,
    D2D1_FILL_MODE_WINDING, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_CAP_STYLE_ROUND, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_LINE_JOIN_ROUND, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry,
    ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BACKGROUND_MODE, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_TOP, DrawTextW, HDC, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows_core::Result;
use windows_numerics::{Matrix3x2, Vector2};

use crate::winui::{OwnedFont, colorref_from_argb, scale};

const GLYPH_SPACE: f32 = 64.0;

struct Renderer {
    factory: ID2D1Factory,
    target: ID2D1DCRenderTarget,
    stroke_style: ID2D1StrokeStyle,
}

impl Renderer {
    fn new() -> Result<Self> {
        // SAFETY: creating a single-threaded Direct2D factory has no preconditions.
        let factory: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        // SAFETY: `factory` is live and `props` specifies a valid GDI-compatible format.
        let target = unsafe { factory.CreateDCRenderTarget(&props)? };
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            ..Default::default()
        };
        // SAFETY: `factory` is live and no dash array is provided.
        let stroke_style = unsafe { factory.CreateStrokeStyle(&stroke_props, None)? };
        Ok(Self {
            factory,
            target,
            stroke_style,
        })
    }
}

thread_local! {
    static RENDERER: RefCell<Option<Renderer>> = const { RefCell::new(None) };
}

fn with_renderer(hdc: HDC, rect: RECT, clear_argb: Option<u32>, draw: impl FnOnce(&Renderer) -> Result<()>) {
    RENDERER.with_borrow_mut(|slot| {
        if slot.is_none() {
            *slot = Renderer::new().ok();
        }
        let Some(renderer) = slot.as_ref() else {
            return;
        };
        // SAFETY: `hdc` and `rect` are valid for the duration of `draw`.
        if unsafe { renderer.target.BindDC(hdc, &rect) }.is_err() {
            *slot = None;
            return;
        }
        // SAFETY: `target` is bound to `hdc`.
        unsafe { renderer.target.BeginDraw() };
        if let Some(bg) = clear_argb {
            let color = d2d_color(bg);
            // SAFETY: clears the cached DC target to the caller's background inside BeginDraw/EndDraw.
            unsafe { renderer.target.Clear(Some(&color)) };
        }
        // SAFETY: setting antialias mode inside BeginDraw/EndDraw.
        unsafe { renderer.target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let _ = draw(renderer);
        // SAFETY: balances `BeginDraw`.
        if unsafe { renderer.target.EndDraw(None, None) }.is_err() {
            *slot = None;
        }
    });
}

fn d2d_color(argb: u32) -> D2D1_COLOR_F {
    let [a, r, g, b] = argb.to_be_bytes();
    D2D1_COLOR_F {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: f32::from(a) / 255.0,
    }
}

const fn pt(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

/// Dialog icons drawn in a 64x64 coordinate space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DialogArt {
    RemoteMonitor,
    Folder,
    Speaker,
    Keyboard,
    Devices,
    Gauge,
    Shield,
    Network,
}

/// Glyphs for the connection bar, drawn in a 12x12 box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarGlyph {
    Pin,
    Unpin,
    Minimize,
    Restore,
    Close,
}

enum Segment {
    Move(f32, f32),
    Line(f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    Arc {
        rx: f32,
        ry: f32,
        large: bool,
        sweep_cw: bool,
        x: f32,
        y: f32,
    },
    Close,
}

struct Shape<'a> {
    segments: &'a [Segment],
    fill: Option<u32>,
    stroke: Option<(u32, f32)>,
    winding: bool,
}

fn build_geometry(
    factory: &ID2D1Factory,
    segments: &[Segment],
    filled: bool,
    winding: bool,
) -> Result<ID2D1PathGeometry> {
    // SAFETY: `factory` is live.
    let geometry = unsafe { factory.CreatePathGeometry()? };
    // SAFETY: `geometry` was just created and has no open sink.
    let sink = unsafe { geometry.Open()? };
    let fill_mode = if winding {
        D2D1_FILL_MODE_WINDING
    } else {
        D2D1_FILL_MODE_ALTERNATE
    };
    // SAFETY: `sink` is open.
    unsafe { sink.SetFillMode(fill_mode) };
    let begin_kind = if filled {
        D2D1_FIGURE_BEGIN_FILLED
    } else {
        D2D1_FIGURE_BEGIN_HOLLOW
    };
    let mut open = false;
    for segment in segments {
        match *segment {
            Segment::Move(x, y) => {
                if open {
                    // SAFETY: `sink` has an open figure.
                    unsafe { sink.EndFigure(D2D1_FIGURE_END_OPEN) };
                }
                // SAFETY: `sink` is open.
                unsafe { sink.BeginFigure(pt(x, y), begin_kind) };
                open = true;
            }
            Segment::Line(x, y) => {
                // SAFETY: a figure is open.
                unsafe { sink.AddLine(pt(x, y)) };
            }
            Segment::Cubic(x1, y1, x2, y2, x, y) => {
                let bezier = D2D1_BEZIER_SEGMENT {
                    point1: pt(x1, y1),
                    point2: pt(x2, y2),
                    point3: pt(x, y),
                };
                // SAFETY: a figure is open.
                unsafe { sink.AddBezier(&bezier) };
            }
            Segment::Arc {
                rx,
                ry,
                large,
                sweep_cw,
                x,
                y,
            } => {
                let arc = D2D1_ARC_SEGMENT {
                    point: pt(x, y),
                    size: D2D_SIZE_F { width: rx, height: ry },
                    rotationAngle: 0.0,
                    sweepDirection: if sweep_cw {
                        D2D1_SWEEP_DIRECTION_CLOCKWISE
                    } else {
                        D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                    },
                    arcSize: if large {
                        D2D1_ARC_SIZE_LARGE
                    } else {
                        D2D1_ARC_SIZE_SMALL
                    },
                };
                // SAFETY: a figure is open.
                unsafe { sink.AddArc(&arc) };
            }
            Segment::Close => {
                if open {
                    // SAFETY: a figure is open.
                    unsafe { sink.EndFigure(D2D1_FIGURE_END_CLOSED) };
                    open = false;
                }
            }
        }
    }
    if open {
        // SAFETY: closes the final open figure.
        unsafe { sink.EndFigure(D2D1_FIGURE_END_OPEN) };
    }
    // SAFETY: closes the path sink.
    unsafe { sink.Close()? };
    Ok(geometry)
}

fn render_shapes(renderer: &Renderer, shapes: &[Shape<'_>], transform: Matrix3x2) -> Result<()> {
    // SAFETY: inside BeginDraw/EndDraw.
    unsafe { renderer.target.SetTransform(&transform) };
    for shape in shapes {
        if let Some(fill) = shape.fill {
            let geometry = build_geometry(&renderer.factory, shape.segments, true, shape.winding)?;
            let color = d2d_color(fill);
            // SAFETY: `target` is live.
            let brush = unsafe { renderer.target.CreateSolidColorBrush(&color, None)? };
            // SAFETY: inside BeginDraw/EndDraw with live geometry and brush.
            unsafe { renderer.target.FillGeometry(&geometry, &brush, None) };
        }
        if let Some((stroke, width)) = shape.stroke {
            let geometry = build_geometry(&renderer.factory, shape.segments, false, shape.winding)?;
            let color = d2d_color(stroke);
            // SAFETY: `target` is live.
            let brush = unsafe { renderer.target.CreateSolidColorBrush(&color, None)? };
            // SAFETY: inside BeginDraw/EndDraw with live geometry, brush and stroke style.
            unsafe {
                renderer
                    .target
                    .DrawGeometry(&geometry, &brush, width, &renderer.stroke_style);
            };
        }
    }
    Ok(())
}

fn uniform_transform(rect: RECT, logical: f32) -> Matrix3x2 {
    #[expect(clippy::as_conversions, reason = "RECT dimensions are small screen pixel counts")]
    let width = (rect.right - rect.left).max(1) as f32;
    #[expect(clippy::as_conversions, reason = "RECT dimensions are small screen pixel counts")]
    let height = (rect.bottom - rect.top).max(1) as f32;
    let factor = (width / logical).min(height / logical);
    let dx = (width - logical * factor) * 0.5;
    let dy = (height - logical * factor) * 0.5;
    Matrix3x2 {
        M11: factor,
        M12: 0.0,
        M21: 0.0,
        M22: factor,
        M31: dx,
        M32: dy,
    }
}

fn shapes_for(art: DialogArt) -> &'static [Shape<'static>] {
    use Segment::{Arc, Close, Cubic, Line, Move};
    match art {
        DialogArt::RemoteMonitor => &[
            Shape {
                segments: &[
                    Move(26.0, 42.0),
                    Line(38.0, 42.0),
                    Line(41.0, 53.0),
                    Line(23.0, 53.0),
                    Close,
                    Move(16.0, 53.0),
                    Line(48.0, 53.0),
                    Line(48.0, 58.0),
                    Line(16.0, 58.0),
                    Close,
                ],
                fill: Some(0xFF6B_7C93),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[
                    Move(8.0, 6.0),
                    Line(56.0, 6.0),
                    Arc {
                        rx: 3.0,
                        ry: 3.0,
                        large: false,
                        sweep_cw: true,
                        x: 59.0,
                        y: 9.0,
                    },
                    Line(59.0, 41.0),
                    Arc {
                        rx: 3.0,
                        ry: 3.0,
                        large: false,
                        sweep_cw: true,
                        x: 56.0,
                        y: 44.0,
                    },
                    Line(8.0, 44.0),
                    Arc {
                        rx: 3.0,
                        ry: 3.0,
                        large: false,
                        sweep_cw: true,
                        x: 5.0,
                        y: 41.0,
                    },
                    Line(5.0, 9.0),
                    Arc {
                        rx: 3.0,
                        ry: 3.0,
                        large: false,
                        sweep_cw: true,
                        x: 8.0,
                        y: 6.0,
                    },
                    Close,
                ],
                fill: Some(0xFF2F_5C9E),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[
                    Move(10.0, 11.0),
                    Line(54.0, 11.0),
                    Line(54.0, 39.0),
                    Line(10.0, 39.0),
                    Close,
                ],
                fill: Some(0xFF8C_C4F2),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[
                    Move(10.0, 11.0),
                    Line(54.0, 11.0),
                    Line(54.0, 22.0),
                    Cubic(40.0, 26.0, 24.0, 24.0, 10.0, 28.0),
                    Close,
                ],
                fill: Some(0xFFC9_E4FA),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[
                    Move(19.0, 21.0),
                    Line(40.0, 21.0),
                    Move(35.0, 16.0),
                    Line(41.0, 21.0),
                    Line(35.0, 26.0),
                    Move(45.0, 31.0),
                    Line(24.0, 31.0),
                    Move(29.0, 26.0),
                    Line(23.0, 31.0),
                    Line(29.0, 36.0),
                ],
                fill: None,
                stroke: Some((0xFF1F_7A3D, 3.0)),
                winding: false,
            },
        ],
        DialogArt::Folder => &[
            Shape {
                segments: &[
                    Move(6.0, 14.0),
                    Line(26.0, 14.0),
                    Line(31.0, 20.0),
                    Line(58.0, 20.0),
                    Line(58.0, 52.0),
                    Line(6.0, 52.0),
                    Close,
                ],
                fill: Some(0xFFE3_B341),
                stroke: Some((0xFFB8_892A, 1.5)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(6.0, 26.0),
                    Line(58.0, 26.0),
                    Line(58.0, 52.0),
                    Line(6.0, 52.0),
                    Close,
                ],
                fill: Some(0xFFF5_D36B),
                stroke: None,
                winding: false,
            },
        ],
        DialogArt::Speaker => &[
            Shape {
                segments: &[
                    Move(10.0, 24.0),
                    Line(22.0, 24.0),
                    Line(36.0, 12.0),
                    Line(36.0, 52.0),
                    Line(22.0, 40.0),
                    Line(10.0, 40.0),
                    Close,
                ],
                fill: Some(0xFF5B_6B80),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[
                    Move(42.0, 22.0),
                    Cubic(47.0, 28.0, 47.0, 36.0, 42.0, 42.0),
                    Move(48.0, 14.0),
                    Cubic(57.0, 24.0, 57.0, 40.0, 48.0, 50.0),
                ],
                fill: None,
                stroke: Some((0xFF2F_5C9E, 3.0)),
                winding: false,
            },
        ],
        DialogArt::Keyboard => &[
            Shape {
                segments: &[
                    Move(4.0, 18.0),
                    Line(60.0, 18.0),
                    Line(60.0, 46.0),
                    Line(4.0, 46.0),
                    Close,
                ],
                fill: Some(0xFFC9_D3DF),
                stroke: Some((0xFF5B_6B80, 2.0)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(10.0, 24.0),
                    Line(14.0, 24.0),
                    Line(14.0, 28.0),
                    Line(10.0, 28.0),
                    Close,
                    Move(18.0, 24.0),
                    Line(22.0, 24.0),
                    Line(22.0, 28.0),
                    Line(18.0, 28.0),
                    Close,
                    Move(26.0, 24.0),
                    Line(30.0, 24.0),
                    Line(30.0, 28.0),
                    Line(26.0, 28.0),
                    Close,
                    Move(34.0, 24.0),
                    Line(38.0, 24.0),
                    Line(38.0, 28.0),
                    Line(34.0, 28.0),
                    Close,
                    Move(42.0, 24.0),
                    Line(46.0, 24.0),
                    Line(46.0, 28.0),
                    Line(42.0, 28.0),
                    Close,
                    Move(50.0, 24.0),
                    Line(54.0, 24.0),
                    Line(54.0, 28.0),
                    Line(50.0, 28.0),
                    Close,
                    Move(10.0, 32.0),
                    Line(14.0, 32.0),
                    Line(14.0, 36.0),
                    Line(10.0, 36.0),
                    Close,
                    Move(18.0, 32.0),
                    Line(22.0, 32.0),
                    Line(22.0, 36.0),
                    Line(18.0, 36.0),
                    Close,
                    Move(26.0, 32.0),
                    Line(30.0, 32.0),
                    Line(30.0, 36.0),
                    Line(26.0, 36.0),
                    Close,
                    Move(34.0, 32.0),
                    Line(38.0, 32.0),
                    Line(38.0, 36.0),
                    Line(34.0, 36.0),
                    Close,
                    Move(42.0, 32.0),
                    Line(46.0, 32.0),
                    Line(46.0, 36.0),
                    Line(42.0, 36.0),
                    Close,
                    Move(50.0, 32.0),
                    Line(54.0, 32.0),
                    Line(54.0, 36.0),
                    Line(50.0, 36.0),
                    Close,
                    Move(18.0, 40.0),
                    Line(46.0, 40.0),
                    Line(46.0, 43.0),
                    Line(18.0, 43.0),
                    Close,
                ],
                fill: Some(0xFF5B_6B80),
                stroke: None,
                winding: false,
            },
        ],
        DialogArt::Devices => &[
            Shape {
                segments: &[
                    Move(16.0, 8.0),
                    Line(44.0, 8.0),
                    Line(44.0, 22.0),
                    Line(16.0, 22.0),
                    Close,
                ],
                fill: Some(0xFFFF_FFFF),
                stroke: Some((0xFF5B_6B80, 2.0)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(6.0, 22.0),
                    Line(58.0, 22.0),
                    Line(58.0, 46.0),
                    Line(6.0, 46.0),
                    Close,
                ],
                fill: Some(0xFFC9_D3DF),
                stroke: Some((0xFF5B_6B80, 2.0)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(16.0, 38.0),
                    Line(48.0, 38.0),
                    Line(48.0, 56.0),
                    Line(16.0, 56.0),
                    Close,
                ],
                fill: Some(0xFFFF_FFFF),
                stroke: Some((0xFF5B_6B80, 2.0)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(12.0, 28.0),
                    Line(18.0, 28.0),
                    Line(18.0, 31.0),
                    Line(12.0, 31.0),
                    Close,
                ],
                fill: Some(0xFF2F_5C9E),
                stroke: None,
                winding: false,
            },
        ],
        DialogArt::Gauge => &[
            Shape {
                segments: &[
                    Move(6.0, 46.0),
                    Arc {
                        rx: 26.0,
                        ry: 26.0,
                        large: false,
                        sweep_cw: true,
                        x: 58.0,
                        y: 46.0,
                    },
                    Close,
                ],
                fill: Some(0xFFDC_E6F2),
                stroke: Some((0xFF5B_6B80, 2.0)),
                winding: false,
            },
            Shape {
                segments: &[Move(32.0, 46.0), Line(46.0, 24.0)],
                fill: None,
                stroke: Some((0xFFC0_392B, 3.5)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(28.0, 46.0),
                    Arc {
                        rx: 4.0,
                        ry: 4.0,
                        large: false,
                        sweep_cw: false,
                        x: 36.0,
                        y: 46.0,
                    },
                    Arc {
                        rx: 4.0,
                        ry: 4.0,
                        large: false,
                        sweep_cw: false,
                        x: 28.0,
                        y: 46.0,
                    },
                    Close,
                ],
                fill: Some(0xFF5B_6B80),
                stroke: None,
                winding: false,
            },
        ],
        DialogArt::Shield => &[
            Shape {
                segments: &[
                    Move(32.0, 6.0),
                    Line(54.0, 14.0),
                    Line(54.0, 32.0),
                    Cubic(54.0, 44.0, 44.0, 54.0, 32.0, 58.0),
                    Cubic(20.0, 54.0, 10.0, 44.0, 10.0, 32.0),
                    Line(10.0, 14.0),
                    Close,
                ],
                fill: Some(0xFF2F_5C9E),
                stroke: None,
                winding: false,
            },
            Shape {
                segments: &[Move(21.0, 32.0), Line(29.0, 40.0), Line(44.0, 22.0)],
                fill: None,
                stroke: Some((0xFFFF_FFFF, 4.0)),
                winding: false,
            },
        ],
        DialogArt::Network => &[
            Shape {
                segments: &[
                    Move(32.0, 18.0),
                    Line(14.0, 46.0),
                    Move(32.0, 18.0),
                    Line(50.0, 46.0),
                    Move(14.0, 46.0),
                    Line(50.0, 46.0),
                ],
                fill: None,
                stroke: Some((0xFF5B_6B80, 3.0)),
                winding: false,
            },
            Shape {
                segments: &[
                    Move(24.0, 8.0),
                    Line(40.0, 8.0),
                    Line(40.0, 26.0),
                    Line(24.0, 26.0),
                    Close,
                    Move(6.0, 40.0),
                    Line(22.0, 40.0),
                    Line(22.0, 56.0),
                    Line(6.0, 56.0),
                    Close,
                    Move(42.0, 40.0),
                    Line(58.0, 40.0),
                    Line(58.0, 56.0),
                    Line(42.0, 56.0),
                    Close,
                ],
                fill: Some(0xFF2F_5C9E),
                stroke: None,
                winding: false,
            },
        ],
    }
}

/// Draws a dialog icon scaled uniformly into `rect`, clearing to `bg_argb`.
pub(crate) fn draw_dialog_art(hdc: HDC, rect: RECT, art: DialogArt, bg_argb: u32) {
    with_renderer(hdc, rect, Some(bg_argb), |renderer| {
        render_shapes(renderer, shapes_for(art), uniform_transform(rect, GLYPH_SPACE))
    });
}

/// Draws the top dialog banner (`#DCE6F4` to `#F8FBFC` gradient, monitor icon, and two-line title).
pub(crate) fn draw_banner(hdc: HDC, rect: RECT, dpi: u32) {
    with_renderer(hdc, rect, None, |renderer| {
        #[expect(clippy::as_conversions, reason = "banner dimensions are small pixel counts")]
        let width = (rect.right - rect.left).max(1) as f32;
        #[expect(clippy::as_conversions, reason = "banner dimensions are small pixel counts")]
        let height = (rect.bottom - rect.top).max(1) as f32;

        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: d2d_color(0xFFDC_E6F4),
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: d2d_color(0xFFF8_FBFC),
            },
        ];
        // SAFETY: `target` is live and `stops` is a valid slice.
        let collection = unsafe {
            renderer
                .target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?
        };
        let grad_props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: pt(0.0, 0.0),
            endPoint: pt(0.0, height),
        };
        // SAFETY: `target` and `collection` are live.
        let brush = unsafe {
            renderer
                .target
                .CreateLinearGradientBrush(&grad_props, None, &collection)?
        };
        let identity = Matrix3x2::identity();
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.SetTransform(&identity) };
        let fill_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: width,
            bottom: height,
        };
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.FillRectangle(&fill_rect, &brush) };

        #[expect(clippy::as_conversions, reason = "icon size is a small pixel count")]
        let icon_size = scale(56.0, dpi) as f32;
        #[expect(clippy::as_conversions, reason = "icon offset is a small pixel count")]
        let icon_x = scale(12.0, dpi) as f32;
        #[expect(clippy::as_conversions, reason = "icon offset is a small pixel count")]
        let icon_y = scale(4.0, dpi) as f32;
        let factor = icon_size / GLYPH_SPACE;
        let icon_transform = Matrix3x2 {
            M11: factor,
            M12: 0.0,
            M21: 0.0,
            M22: factor,
            M31: icon_x,
            M32: icon_y,
        };
        render_shapes(renderer, shapes_for(DialogArt::RemoteMonitor), icon_transform)
    });

    // Draw crisp ClearType title text via GDI on top of the gradient.
    let title_font = OwnedFont::new(dpi, 22.0, false);
    let sub_font = OwnedFont::new(dpi, 24.0, true);
    // SAFETY: `hdc` is a live device context.
    let old_mode = unsafe { SetBkMode(hdc, TRANSPARENT) };
    // SAFETY: `hdc` is a live device context.
    let old_color = unsafe { SetTextColor(hdc, colorref_from_argb(0xFF0F_3B91)) };

    let mut line1: Vec<u16> = "Remote Desktop".encode_utf16().collect();
    let mut r1 = RECT {
        left: rect.left + scale(76.0, dpi),
        top: rect.top + scale(7.0, dpi),
        right: rect.right - scale(8.0, dpi),
        bottom: rect.bottom,
    };
    // SAFETY: `title_font` is live.
    let old_font = unsafe { SelectObject(hdc, title_font.handle().into()) };
    // SAFETY: `hdc`, `line1` and `r1` are valid.
    unsafe { DrawTextW(hdc, &mut line1, &mut r1, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX) };

    let mut line2: Vec<u16> = "Connection".encode_utf16().collect();
    let mut r2 = RECT {
        left: rect.left + scale(76.0, dpi),
        top: rect.top + scale(28.0, dpi),
        right: rect.right - scale(8.0, dpi),
        bottom: rect.bottom,
    };
    // SAFETY: `sub_font` is live.
    unsafe { SelectObject(hdc, sub_font.handle().into()) };
    // SAFETY: `hdc`, `line2` and `r2` are valid.
    unsafe { DrawTextW(hdc, &mut line2, &mut r2, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX) };

    // SAFETY: restores the prior GDI state before fonts drop.
    unsafe { SelectObject(hdc, old_font) };
    // SAFETY: restores the prior text color.
    unsafe { SetTextColor(hdc, old_color) };
    // SAFETY: restores the prior background mode.
    unsafe { SetBkMode(hdc, BACKGROUND_MODE(u32::try_from(old_mode).unwrap_or(0))) };
}

/// Draws the round blue chevron icon (`16x16` logical space) inside `rect`, clearing to `bg_argb`.
pub(crate) fn draw_options_chevron(hdc: HDC, rect: RECT, up: bool, bg_argb: u32) {
    with_renderer(hdc, rect, Some(bg_argb), |renderer| {
        let transform = uniform_transform(rect, 16.0);
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.SetTransform(&transform) };
        let ellipse = D2D1_ELLIPSE {
            point: pt(8.0, 8.0),
            radiusX: 7.5,
            radiusY: 7.5,
        };
        let fill = d2d_color(0xFF3C_78B5);
        // SAFETY: `target` is live.
        let fill_brush = unsafe { renderer.target.CreateSolidColorBrush(&fill, None)? };
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.FillEllipse(&ellipse, &fill_brush) };
        let stroke = d2d_color(0xFF2B_5A8C);
        // SAFETY: `target` is live.
        let stroke_brush = unsafe { renderer.target.CreateSolidColorBrush(&stroke, None)? };
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.DrawEllipse(&ellipse, &stroke_brush, 1.0, None) };

        let segments = if up {
            [
                Segment::Move(4.5, 10.0),
                Segment::Line(8.0, 6.5),
                Segment::Line(11.5, 10.0),
            ]
        } else {
            [
                Segment::Move(4.5, 6.0),
                Segment::Line(8.0, 9.5),
                Segment::Line(11.5, 6.0),
            ]
        };
        let geometry = build_geometry(&renderer.factory, &segments, false, false)?;
        let white = d2d_color(0xFFFF_FFFF);
        // SAFETY: `target` is live.
        let white_brush = unsafe { renderer.target.CreateSolidColorBrush(&white, None)? };
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe {
            renderer
                .target
                .DrawGeometry(&geometry, &white_brush, 1.8, &renderer.stroke_style);
        };
        Ok(())
    });
}

/// Draws a connection bar glyph (12x12 coordinate space) scaled uniformly into `rect`, clearing to `bg_argb`.
pub(crate) fn draw_bar_glyph(hdc: HDC, rect: RECT, glyph: BarGlyph, ink_argb: u32, bg_argb: u32) {
    use Segment::{Close, Line, Move};
    // Coordinates translated from the original 12x12 PathIcon geometries in `art.rs`.
    let (segments, offset): (&[Segment], (f32, f32)) = match glyph {
        BarGlyph::Pin => (
            &[
                Move(2.8485, 0.0),
                Line(10.0485, 0.0),
                Line(10.0485, 4.3515),
                Line(12.8971, 7.2),
                Line(0.0, 7.2),
                Line(2.8485, 4.3515),
                Close,
                Move(4.0485, 4.8485),
                Line(2.8971, 6.0),
                Line(10.0, 6.0),
                Line(8.8485, 4.8485),
                Line(8.8485, 1.2),
                Line(4.0485, 1.2),
                Close,
                Move(5.8485, 6.6),
                Line(7.0485, 6.6),
                Line(7.0485, 10.6),
                Line(5.8485, 10.6),
                Close,
            ],
            (-0.4485, 0.4),
        ),
        BarGlyph::Unpin => (
            &[
                Move(2.8485, 0.0),
                Line(10.0485, 0.0),
                Line(10.0485, 4.3515),
                Line(12.8971, 7.2),
                Line(0.0, 7.2),
                Line(2.8485, 4.3515),
                Close,
                Move(5.8485, 6.6),
                Line(7.0485, 6.6),
                Line(7.0485, 10.6),
                Line(5.8485, 10.6),
                Close,
            ],
            (-0.4485, 0.4),
        ),
        BarGlyph::Minimize => (
            &[Move(0.0, 0.0), Line(9.0, 0.0), Line(9.0, 1.4), Line(0.0, 1.4), Close],
            (1.5, 8.8),
        ),
        BarGlyph::Restore => (
            &[
                Move(0.0, 2.0),
                Line(8.2, 2.0),
                Line(8.2, 10.2),
                Line(0.0, 10.2),
                Close,
                Move(1.2, 9.0),
                Line(7.0, 9.0),
                Line(7.0, 3.2),
                Line(1.2, 3.2),
                Close,
                Move(2.0, 2.6),
                Line(2.0, 0.0),
                Line(10.2, 0.0),
                Line(10.2, 8.2),
                Line(7.6, 8.2),
                Line(7.6, 7.0),
                Line(9.0, 7.0),
                Line(9.0, 1.2),
                Line(3.2, 1.2),
                Line(3.2, 2.6),
                Close,
            ],
            (0.9, 0.9),
        ),
        BarGlyph::Close => (
            &[
                Move(0.9899, 0.0),
                Line(8.9899, 8.0),
                Line(8.0, 8.9899),
                Line(0.0, 0.9899),
                Close,
                Move(8.9899, 0.9899),
                Line(0.9899, 8.9899),
                Line(0.0, 8.0),
                Line(8.0, 0.0),
                Close,
            ],
            (1.505, 1.505),
        ),
    };
    with_renderer(hdc, rect, Some(bg_argb), |renderer| {
        let base = uniform_transform(rect, 12.0);
        let transform = Matrix3x2 {
            M11: base.M11,
            M12: 0.0,
            M21: 0.0,
            M22: base.M22,
            M31: base.M31 + offset.0 * base.M11,
            M32: base.M32 + offset.1 * base.M22,
        };
        let shape = [Shape {
            segments,
            fill: Some(ink_argb),
            stroke: None,
            winding: true,
        }];
        render_shapes(renderer, &shape, transform)
    });
}

/// Draws the 4-bar connection quality glyph (12x12 coordinate space) inside `rect`, clearing to `bg_argb`.
pub(crate) fn draw_quality_glyph(hdc: HDC, rect: RECT, level: u32, ink_argb: u32, bg_argb: u32) {
    with_renderer(hdc, rect, Some(bg_argb), |renderer| {
        let transform = uniform_transform(rect, 12.0);
        // SAFETY: inside BeginDraw/EndDraw.
        unsafe { renderer.target.SetTransform(&transform) };
        let strong = d2d_color(ink_argb);
        let faint = D2D1_COLOR_F {
            a: strong.a * 0.2,
            ..strong
        };
        // SAFETY: `target` is live.
        let strong_brush = unsafe { renderer.target.CreateSolidColorBrush(&strong, None)? };
        // SAFETY: `target` is live.
        let faint_brush = unsafe { renderer.target.CreateSolidColorBrush(&faint, None)? };
        for index in 0..4u32 {
            #[expect(clippy::as_conversions, reason = "index is 0..4")]
            let idx = index as f32;
            let height = 3.0 + idx * 2.5;
            let bar = D2D_RECT_F {
                left: idx * 3.0,
                top: 12.0 - height,
                right: idx * 3.0 + 2.0,
                bottom: 12.0,
            };
            let brush = if index < level { &strong_brush } else { &faint_brush };
            // SAFETY: inside BeginDraw/EndDraw.
            unsafe { renderer.target.FillRectangle(&bar, brush) };
        }
        Ok(())
    });
}
