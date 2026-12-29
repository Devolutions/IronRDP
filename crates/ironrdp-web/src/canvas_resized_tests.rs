#![cfg(target_arch = "wasm32")]

use iron_remote_desktop::SessionBuilder as _;
use ironrdp::pdu::rdp::capability_sets::{Bitmap, BitmapDrawingFlags, CapabilitySet, DemandActive, ServerDemandActive};
use ironrdp::pdu::rdp::finalization_messages::FontPdu;
use ironrdp::pdu::rdp::headers::{ServerDeactivateAll, ShareControlPdu, ShareDataPdu};
use wasm_bindgen_test::wasm_bindgen_test;

use super::monitor_layout_tests::{
    BrowserFixture, disconnect_frame, run_to_end, server_data, server_frame, test_connection_result, test_session,
};
use super::*;

/// The frames of a Deactivation-Reactivation Sequence that gives the desktop this size.
fn reactivation(width: u16, height: u16) -> [Vec<u8>; 3] {
    let bitmap = Bitmap {
        pref_bits_per_pix: 32,
        desktop_width: width,
        desktop_height: height,
        desktop_resize_flag: true,
        drawing_flags: BitmapDrawingFlags::empty(),
    };
    [
        server_frame(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll)),
        server_frame(ShareControlPdu::ServerDemandActive(ServerDemandActive {
            pdu: DemandActive {
                source_descriptor: "test".to_owned(),
                capability_sets: vec![CapabilitySet::Bitmap(bitmap)],
            },
        })),
        server_data(ShareDataPdu::FontMap(FontPdu::default())),
    ]
}

#[wasm_bindgen_test]
async fn the_page_is_told_when_the_server_resizes_the_desktop() {
    // oracle: intent crates/ironrdp-web/INTENT.md §canvas-resized
    let fixture = BrowserFixture::new();
    // The second reactivation leaves the size as it is, so there is nothing to tell.
    for frame in [reactivation(1024, 768), reactivation(1024, 768), reactivation(640, 480)].concat() {
        fixture.deliver(&frame);
    }
    fixture.deliver(&disconnect_frame());

    let seen = js_sys::Array::new();
    let callback: js_sys::Function = js_sys::Function::new_with_args(
        "canvas, seen",
        "return () => { seen.push(`${canvas.width}x${canvas.height}`); throw new Error('from the page'); }",
    )
    .call2(&JsValue::NULL, &fixture.canvas, &seen)
    .expect("create resize callback")
    .unchecked_into();
    let desktop_size = DesktopSize {
        width: 800,
        height: 600,
    };
    let (mut session, _writer_rx) = test_session(
        &fixture,
        None,
        test_connection_result(desktop_size, None, None, None),
        &[],
    );
    // Stands in for `connect()`, which hands the callback from the builder to the session.
    // No test covers that step.
    let builder = SessionBuilder::create().canvas_resized_callback(callback);
    session.canvas_resized_callback = builder.0.borrow().canvas_resized_callback.clone();

    run_to_end(&session).await;

    let seen: Vec<String> = seen.iter().filter_map(|size| size.as_string()).collect();
    assert_eq!(seen, ["1024x768", "640x480"]);
}
