#![cfg(target_arch = "wasm32")]

//! Node, where these tests run, has no `window`, like a worker.

use wasm_bindgen::JsValue;
use wasm_bindgen_test::wasm_bindgen_test;

fn assert_no_window() {
    let window = js_sys::Reflect::has(&js_sys::global(), &JsValue::from_str("window"));
    assert_eq!(window, Ok(false), "the test needs a scope like a worker's");
}

// oracle: regression #2960, a clock read through `window`: it stays at 0 in a worker, so that no timeout for a held
// picture ever ends.
#[wasm_bindgen_test]
async fn the_h264_clock_runs_without_a_window() {
    assert_no_window();
    let before = crate::h264::now();
    gloo_timers::future::TimeoutFuture::new(20).await;
    let waited = crate::h264::now().duration_since(before);
    assert!(10 <= waited.as_millis(), "{waited:?}");
}

// oracle: regression #2960, a user agent read through `window`, which finds none in a worker.
#[wasm_bindgen_test]
fn the_user_agent_is_known_without_a_window() {
    assert_no_window();
    assert!(crate::browser::user_agent().is_some_and(|name| !name.is_empty()));
}
