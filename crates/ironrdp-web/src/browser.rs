//! Globals that a page's main thread and a worker both have.
//!
//! A worker has no `window`, so nothing here goes through it.

use wasm_bindgen::prelude::*;
#[cfg(target_arch = "wasm32")]
use web_sys::Navigator;
use web_sys::Performance;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(thread_local_v2, js_name = performance)]
    static PERFORMANCE: Option<Performance>;
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    // A worker's is a `WorkerNavigator`, which has the same `userAgent`.
    #[wasm_bindgen(thread_local_v2, js_name = navigator)]
    static NAVIGATOR: Option<Navigator>;
}

/// Milliseconds on the monotonic clock of `Performance.now()`, or `None` without a Performance API.
pub(crate) fn performance_now() -> Option<f64> {
    PERFORMANCE.with(|performance| performance.as_ref().map(Performance::now))
}

/// The browser's `navigator.userAgent`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn user_agent() -> Option<String> {
    NAVIGATOR.with(|navigator| navigator.as_ref()?.user_agent().ok())
}

#[cfg(test)]
#[path = "browser_tests.rs"]
mod browser_tests;
