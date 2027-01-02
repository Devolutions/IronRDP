#![cfg(target_arch = "wasm32")]

use iron_remote_desktop::SessionBuilder as _;
use wasm_bindgen_test::wasm_bindgen_test;

use super::*;

/// Puts back the `OffscreenCanvas` class, which Node does not have.
struct Restore(JsValue);

impl Drop for Restore {
    fn drop(&mut self) {
        js_sys::Reflect::set(&js_sys::global(), &JsValue::from_str("OffscreenCanvas"), &self.0)
            .expect("restore OffscreenCanvas");
    }
}

fn offscreen_canvas() -> (Extension, Restore) {
    let previous = js_sys::Function::new_no_args(
        "const previous = globalThis.OffscreenCanvas; globalThis.OffscreenCanvas = class {}; return previous;",
    )
    .call0(&JsValue::NULL)
    .expect("define OffscreenCanvas");
    let canvas = js_sys::Function::new_no_args("return new OffscreenCanvas()")
        .call0(&JsValue::NULL)
        .expect("create an offscreen canvas");
    (
        Extension::create("offscreen_canvas".to_owned(), canvas),
        Restore(previous),
    )
}

fn canvas_element() -> HtmlCanvasElement {
    js_sys::Object::new().unchecked_into()
}

// oracle: mutant in which the last call wins, so that a `renderCanvas` after the extension undoes it.
#[wasm_bindgen_test]
fn the_offscreen_canvas_is_used_in_either_order() {
    let (extension, _restore) = offscreen_canvas();
    let builder = SessionBuilder::create()
        .extension(extension)
        .render_canvas(canvas_element());
    assert!(
        matches!(builder.0.borrow().canvas(), Ok(RenderCanvas::Offscreen(_))),
        "the extension is set before renderCanvas"
    );

    let (extension, _restore) = offscreen_canvas();
    let builder = SessionBuilder::create()
        .render_canvas(canvas_element())
        .extension(extension);
    assert!(
        matches!(builder.0.borrow().canvas(), Ok(RenderCanvas::Offscreen(_))),
        "the extension is set after renderCanvas"
    );
}

// oracle: mutant that draws only on an offscreen canvas, so that a session on the page finds none.
#[wasm_bindgen_test]
fn the_element_is_used_without_the_extension() {
    let builder = SessionBuilder::create().render_canvas(canvas_element());
    assert!(
        matches!(builder.0.borrow().canvas(), Ok(RenderCanvas::Element(_))),
        "only renderCanvas is called"
    );
}
