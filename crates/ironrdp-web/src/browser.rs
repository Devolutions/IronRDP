//! Globals that a page's main thread and a worker both have.
//!
//! A worker has no `window`, so nothing here goes through it.

use wasm_bindgen::prelude::*;
use web_sys::Performance;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(thread_local_v2, js_name = performance)]
    static PERFORMANCE: Option<Performance>;
}

/// Milliseconds on the monotonic clock of `Performance.now()`, or `None` without a Performance API.
pub(crate) fn performance_now() -> Option<f64> {
    PERFORMANCE.with(|performance| performance.as_ref().map(Performance::now))
}

/// The browser's `navigator.userAgent`, or `None` in a scope without one.
///
/// A worker's `navigator` is a `WorkerNavigator`, which has the same property.
#[cfg(target_arch = "wasm32")]
pub(crate) fn user_agent() -> Option<String> {
    let navigator = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("navigator")).ok()?;
    js_sys::Reflect::get(&navigator, &JsValue::from_str("userAgent"))
        .ok()?
        .as_string()
}

#[cfg(test)]
#[path = "browser_tests.rs"]
mod browser_tests;
