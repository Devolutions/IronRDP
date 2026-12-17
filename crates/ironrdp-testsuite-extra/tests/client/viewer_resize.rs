use ironrdp_viewer::app::test_resize_for_new_session as resize_for_new_session;

// oracle: mutant a new session that keeps the size it connected with although the window has another size
#[test]
fn a_new_session_gets_the_window_size_when_its_frame_differs() {
    assert_eq!(
        resize_for_new_session(None, (1280, 720), (1024, 768)),
        Some((1280, 720))
    );
}

// oracle: mutant a resize sent although the new session already has the window's size
#[test]
fn a_new_session_with_the_window_size_gets_no_resize() {
    assert_eq!(resize_for_new_session(None, (1280, 720), (1280, 720)), None);
}

// oracle: mutant a pending resize, which is sent anyway, replaced by the window size read at the first frame
#[test]
fn a_pending_resize_is_kept_for_a_new_session() {
    assert_eq!(resize_for_new_session(Some((800, 600)), (1280, 720), (1024, 768)), None);
}

// oracle: mutant a minimized window, which has no client area, queueing a 0x0 size that is never sent
#[test]
fn a_minimized_window_gets_no_resize() {
    assert_eq!(resize_for_new_session(None, (0, 0), (1024, 768)), None);
}
