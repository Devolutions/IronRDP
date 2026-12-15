use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};

#[test]
fn input_sender_reservation_prevents_state_changes_without_queue_capacity() {
    let (sender, mut receiver) = RdpInputSender::channel(1);
    let permit = sender.try_reserve().expect("the empty queue has capacity");
    assert!(sender.try_reserve().is_err());

    permit.send(RdpInputEvent::Resize {
        width: 1024,
        height: 768,
        scale_factor: 100,
        physical_size: None,
    });

    assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
}

// oracle: mutant deferring every read under continuous input or counting an unused permit as an event.
#[test]
fn queued_input_only_defers_one_network_read_at_a_time() {
    let (sender, mut receiver) = RdpInputSender::channel(2);
    let mut defer_read = ironrdp_client::rdp::__test_input_priority();
    assert!(!defer_read(&receiver));
    let permit = sender.try_reserve().unwrap();
    assert!(!defer_read(&receiver));
    permit.send(RdpInputEvent::Resize {
        width: 1280,
        height: 720,
        scale_factor: 100,
        physical_size: None,
    });
    sender.try_send(RdpInputEvent::Close).unwrap();
    assert!(defer_read(&receiver));
    assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
    // Even a full queue only gets one turn before the transport is eligible.
    assert!(!defer_read(&receiver));
    assert!(defer_read(&receiver));
    assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Close)));
    assert!(!defer_read(&receiver));
    assert!(!defer_read(&receiver));
}
