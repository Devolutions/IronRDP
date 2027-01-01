#![cfg(target_arch = "wasm32")]

use core::num::NonZeroU32;

use ironrdp::pdu::geometry::InclusiveRectangle;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_test::wasm_bindgen_test;
use web_sys::OffscreenCanvas;

use crate::canvas::{Canvas, RenderCanvas};

/// Puts back the globals a test replaced.
struct Restore(js_sys::Function);

impl Drop for Restore {
    fn drop(&mut self) {
        self.0.call0(&JsValue::NULL).expect("restore the globals");
    }
}

/// An offscreen canvas that notes what is drawn, in a scope without the 2D context class of a canvas element.
///
/// It refuses a second `getContext`, as Firefox 153 does on a canvas that came from a page.
fn worker_canvas() -> (OffscreenCanvas, js_sys::Array, Restore) {
    let fixture = js_sys::Function::new_no_args(
        r#"
        const names = ["CanvasRenderingContext2D", "OffscreenCanvasRenderingContext2D", "ImageData"];
        const previous = names.map((name) => [name, globalThis[name]]);
        const drawn = [];
        let asked = false;
        delete globalThis.CanvasRenderingContext2D;
        globalThis.OffscreenCanvasRenderingContext2D = class {
            putImageData(image, x, y) { drawn.push([x, y, image.width, image.height, ...image.data].join()); }
        };
        globalThis.ImageData = class {
            constructor(data, width, height) { this.data = data.slice(); this.width = width; this.height = height; }
        };
        return {
            drawn,
            canvas: {
                getContext() {
                    if (asked) throw new Error("a second getContext");
                    asked = true;
                    return new OffscreenCanvasRenderingContext2D();
                },
            },
            restore() {
                for (const [name, value] of previous) {
                    if (value === undefined) delete globalThis[name];
                    else globalThis[name] = value;
                }
            },
        };
        "#,
    )
    .call0(&JsValue::NULL)
    .expect("create the canvas");
    let get = |name| js_sys::Reflect::get(&fixture, &JsValue::from_str(name)).expect("read the fixture");
    (
        get("canvas").unchecked_into(),
        get("drawn").unchecked_into(),
        Restore(get("restore").unchecked_into()),
    )
}

fn size(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("a size above zero")
}

// oracle: regression #2960, a 2D context accepted only from a canvas element.
#[wasm_bindgen_test]
fn a_region_is_drawn_on_the_canvas_of_a_worker() {
    let (offscreen, drawn, _restore) = worker_canvas();
    let mut canvas =
        Canvas::new(RenderCanvas::Offscreen(offscreen.clone()), size(8), size(6)).expect("a worker's canvas");
    assert_eq!((offscreen.width(), offscreen.height()), (8, 6));

    let region = InclusiveRectangle {
        left: 3,
        top: 2,
        right: 4,
        bottom: 2,
    };
    canvas
        .draw(&mut [1, 2, 3, 0, 4, 5, 6, 0], region)
        .expect("draw a region");
    let drawn = drawn.get(0).as_string().expect("a drawn region");
    let drawn: Vec<&str> = drawn.split(',').collect();
    let (place_and_size, pixels) = drawn.split_at(4);
    assert_eq!(place_and_size, ["3", "2", "2", "1"], "place and size");
    let colors: Vec<&[&str]> = pixels.chunks(4).map(|pixel| &pixel[..3]).collect();
    assert_eq!(colors, [["1", "2", "3"], ["4", "5", "6"]], "red, green and blue");
    // oracle: mutant that leaves the alpha at 0, so that the region is drawn and nothing shows.
    let alphas: Vec<&str> = pixels.chunks(4).map(|pixel| pixel[3]).collect();
    assert_eq!(alphas, ["255", "255"], "opaque pixels");

    canvas.resize(size(16), size(12));
    assert_eq!((offscreen.width(), offscreen.height()), (16, 12));
}

// oracle: reference Firefox 153, where a second `getContext` on a canvas that came from a page throws.
#[wasm_bindgen_test]
fn a_second_session_draws_on_the_same_canvas() {
    let (offscreen, drawn, _restore) = worker_canvas();
    let first = Canvas::new(RenderCanvas::Offscreen(offscreen.clone()), size(8), size(6)).expect("the first session");
    drop(first);

    let mut second = Canvas::new(RenderCanvas::Offscreen(offscreen), size(16), size(12)).expect("the second session");
    second.resize(size(4), size(3));
    let region = InclusiveRectangle {
        left: 1,
        top: 2,
        right: 1,
        bottom: 2,
    };
    second.draw(&mut [7, 8, 9, 0], region).expect("draw a region");
    assert_eq!(drawn.length(), 1, "the second session draws");
}

#[wasm_bindgen_test]
fn a_context_that_cannot_draw_is_refused_at_once() {
    // oracle: mutant that takes any object, and fails only at the first picture.
    let canvas = js_sys::Function::new_no_args("return { getContext() { return {}; } }")
        .call0(&JsValue::NULL)
        .expect("create the canvas");
    assert!(Canvas::new(RenderCanvas::Offscreen(canvas.unchecked_into()), size(8), size(6)).is_err());
}
