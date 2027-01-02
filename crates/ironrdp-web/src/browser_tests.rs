#![cfg(target_arch = "wasm32")]

//! Node, where these tests run, has no `window`, like a worker.

use futures_channel::mpsc;
use ironrdp::cliprdr::backend::CliprdrBackend as _;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_test::wasm_bindgen_test;

use crate::clipboard::{JsClipboardCallbacks, WasmClipboard, WasmClipboardBackend, WasmClipboardMessageProxy};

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

fn clipboard_backend() -> WasmClipboardBackend {
    let (sender, _) = mpsc::unbounded();
    let callbacks = JsClipboardCallbacks {
        on_remote_clipboard_changed: js_sys::Function::new_no_args(""),
        on_force_clipboard_update: None,
        on_files_available: None,
        on_file_contents_request: None,
        on_file_contents_response: None,
        on_lock: None,
        on_unlock: None,
        on_locks_expired: None,
        on_format_list_response: None,
    };
    WasmClipboard::new(WasmClipboardMessageProxy::new(sender), callbacks).backend()
}

// oracle: regression #2960, a clock read through `window`: a worker then gets the time of day, which can jump.
#[wasm_bindgen_test]
async fn the_clipboard_clock_is_monotonic_without_a_window() {
    assert_no_window();
    let backend = clipboard_backend();
    let before = backend.now_ms();
    // `Performance.now()` counts from the start of the process, and `Date.now()` passed this value in 2001.
    assert!(before < 1_000_000_000_000, "{before} ms is the time of day");
    gloo_timers::future::TimeoutFuture::new(20).await;
    let waited = backend.elapsed_ms(before);
    assert!(10 <= waited, "{waited} ms");
}

/// Puts back the scope's own `navigator`, if it has one.
struct RestoreNavigator(js_sys::Function);

impl Drop for RestoreNavigator {
    fn drop(&mut self) {
        self.0.call0(&JsValue::NULL).expect("restore navigator");
    }
}

/// Gives the scope a `navigator` with this user agent, because not every version of Node has one.
/// Without a user agent, the scope has no `navigator`.
fn define_user_agent(name: Option<&str>) -> RestoreNavigator {
    let restore = js_sys::Function::new_with_args(
        "userAgent",
        r#"
        const previous = Object.getOwnPropertyDescriptor(globalThis, "navigator");
        Object.defineProperty(globalThis, "navigator", {
            value: userAgent === undefined ? undefined : { userAgent },
            configurable: true,
        });
        return () => {
            delete globalThis.navigator;
            if (previous) Object.defineProperty(globalThis, "navigator", previous);
        };
        "#,
    )
    .call1(&JsValue::NULL, &name.map_or(JsValue::UNDEFINED, JsValue::from_str))
    .expect("define navigator");
    RestoreNavigator(restore.unchecked_into())
}

// oracle: regression #2960, a user agent read through `window`, which finds none in a worker.
#[wasm_bindgen_test]
fn the_user_agent_is_known_without_a_window() {
    assert_no_window();
    let _restore = define_user_agent(Some("a worker's browser"));
    assert_eq!(crate::browser::user_agent().as_deref(), Some("a worker's browser"));
}

// A kept value would make the other tests depend on their order, which differs between builds.
// oracle: mutant keeping the `navigator` of the first call.
#[wasm_bindgen_test]
fn the_user_agent_is_read_on_each_call() {
    for name in ["one browser", "another browser"] {
        let _restore = define_user_agent(Some(name));
        assert_eq!(crate::browser::user_agent().as_deref(), Some(name));
    }
}

// oracle: mutant expecting a `navigator`, which ends the session where there is none.
#[wasm_bindgen_test]
fn a_scope_without_a_navigator_has_no_user_agent() {
    let _restore = define_user_agent(None);
    assert_eq!(crate::browser::user_agent(), None);
}
