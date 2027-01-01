use core::num::NonZeroU32;

#[cfg(target_arch = "wasm32")]
use anyhow::anyhow;
use ironrdp::pdu::geometry::InclusiveRectangle;
#[cfg(target_arch = "wasm32")]
use ironrdp::pdu::geometry::Rectangle as _;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::Clamped;
use wasm_bindgen::prelude::*;
use web_sys::{HtmlCanvasElement, ImageData, OffscreenCanvas};

#[wasm_bindgen]
extern "C" {
    /// The 2D context of a canvas element or of an offscreen canvas, which draw image data alike.
    type Context2d;

    #[wasm_bindgen(method, catch, js_name = putImageData)]
    fn put_image_data(this: &Context2d, image: &ImageData, x: f64, y: f64) -> Result<(), JsValue>;
}

/// The canvas a session draws on.
#[derive(Clone)]
pub(crate) enum RenderCanvas {
    /// The page's canvas element, which only the main thread can use.
    Element(HtmlCanvasElement),
    /// A canvas that isn't tied to the page, which a worker can use as well.
    Offscreen(OffscreenCanvas),
}

impl RenderCanvas {
    fn resize(&self, width: NonZeroU32, height: NonZeroU32) {
        match self {
            Self::Element(canvas) => {
                canvas.set_width(width.get());
                canvas.set_height(height.get());
            }
            Self::Offscreen(canvas) => {
                canvas.set_width(width.get());
                canvas.set_height(height.get());
            }
        }
    }
}

/// Web render surface: blits each dirty region to the canvas with `put_image_data`.
pub(crate) struct Canvas {
    canvas: RenderCanvas,
    ctx: Context2d,
}

impl Canvas {
    pub(crate) fn new(render_canvas: RenderCanvas, width: NonZeroU32, height: NonZeroU32) -> anyhow::Result<Self> {
        render_canvas.resize(width, height);
        let ctx = context_2d(&render_canvas)?;

        Ok(Self {
            canvas: render_canvas,
            ctx,
        })
    }

    /// Resizes the backing store. Note: this also clears the canvas and resets 2D context state;
    /// the cached `ctx` stays valid.
    pub(crate) fn resize(&mut self, width: NonZeroU32, height: NonZeroU32) {
        self.canvas.resize(width, height);
    }

    /// Blits a dirty region with `put_image_data`. Forces alpha opaque first: the framebuffer isn't
    /// guaranteed opaque (zero-init columns, QOI-RGBA) and `put_image_data` stores alpha verbatim.
    pub(crate) fn draw(&self, buffer: &mut [u8], region: InclusiveRectangle) -> anyhow::Result<()> {
        for pixel in buffer.chunks_exact_mut(4) {
            pixel[3] = 0xFF;
        }

        #[cfg(target_arch = "wasm32")]
        {
            let image = ImageData::new_with_u8_clamped_array_and_sh(
                Clamped(&*buffer),
                u32::from(region.width()),
                u32::from(region.height()),
            )
            .map_err(|err| anyhow!("ImageData::new failed: {err:?}"))?;
            self.ctx
                .put_image_data(&image, f64::from(region.left), f64::from(region.top))
                .map_err(|err| anyhow!("put_image_data failed: {err:?}"))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (&self.ctx, buffer, region);
            unimplemented!("web canvas is only available on wasm32")
        }
    }
}

#[cfg(target_arch = "wasm32")]
std::thread_local! {
    /// The 2D context of each offscreen canvas that a session has drawn on, for the next session on the same canvas.
    ///
    /// Firefox 153 throws on a second `getContext` on a canvas that came from a page.
    /// A page can hand a canvas over only once.
    static OFFSCREEN_CONTEXTS: js_sys::WeakMap = js_sys::WeakMap::new();
}

/// Acquires the canvas 2D context (wasm only; panics on other targets).
fn context_2d(canvas: &RenderCanvas) -> anyhow::Result<Context2d> {
    #[cfg(target_arch = "wasm32")]
    {
        match canvas {
            RenderCanvas::Element(canvas) => canvas.get_context("2d"),
            RenderCanvas::Offscreen(canvas) => {
                let known = OFFSCREEN_CONTEXTS.with(|contexts| contexts.get(canvas));
                if !known.is_undefined() {
                    return Ok(known.unchecked_into());
                }
                canvas.get_context("2d")
            }
        }
        .map_err(|err| anyhow!("get_context(\"2d\") failed: {err:?}"))?
        .ok_or_else(|| anyhow!("canvas has no 2D context"))
        .and_then(|context| {
            let draw = js_sys::Reflect::get(&context, &JsValue::from_str("putImageData"));
            if draw.is_ok_and(|draw| draw.is_function()) {
                if let RenderCanvas::Offscreen(canvas) = canvas {
                    OFFSCREEN_CONTEXTS.with(|contexts| contexts.set(canvas, &context));
                }
                Ok(context.unchecked_into())
            } else {
                Err(anyhow!("2D context cannot draw image data"))
            }
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = canvas;
        unimplemented!("web canvas is only available on wasm32")
    }
}

#[cfg(test)]
#[path = "canvas_tests.rs"]
mod canvas_tests;
