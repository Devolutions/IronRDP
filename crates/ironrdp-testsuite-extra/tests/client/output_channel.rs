use core::num::NonZeroU16;
use core::time::Duration;
use std::sync::Arc;

use ironrdp_client::output_channel::{DropPolicy, output_channel};
use ironrdp_client::rdp::{DesktopUpdate, RdpOutputEvent};
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::geometry::InclusiveRectangle;

fn pointer_bitmap(hotspot_x: u16) -> RdpOutputEvent {
    RdpOutputEvent::PointerBitmap(Arc::new(DecodedPointer {
        width: 1,
        height: 1,
        hotspot_x,
        hotspot_y: 0,
        bitmap_data: vec![0u8; 4],
    }))
}

fn image_event(width: u16) -> RdpOutputEvent {
    RdpOutputEvent::Image {
        buffer: vec![0u32; usize::from(width)],
        width: NonZeroU16::new(width).unwrap(),
        height: NonZeroU16::new(1).unwrap(),
    }
}

#[test]
fn desktop_update_validates_packed_region_shape() {
    let width = NonZeroU16::new(4).unwrap();
    let height = NonZeroU16::new(3).unwrap();
    let region = InclusiveRectangle {
        left: 1,
        top: 1,
        right: 3,
        bottom: 2,
    };
    let update = DesktopUpdate::new(vec![1, 2, 3, 4, 5, 6], width, height, region.clone()).expect("valid update");

    assert_eq!(update.buffer(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(update.width(), width);
    assert_eq!(update.height(), height);
    assert_eq!(update.region(), region);
    assert!(DesktopUpdate::new(vec![0; 5], width, height, region).is_none());
    assert!(
        DesktopUpdate::new(
            vec![0],
            width,
            height,
            InclusiveRectangle {
                left: 4,
                top: 0,
                right: 4,
                bottom: 0,
            },
        )
        .is_none()
    );
}

#[test]
fn drop_policy_classification() {
    assert_eq!(image_event(1).drop_policy(), DropPolicy::LatestOnly);
    assert_eq!(RdpOutputEvent::PointerDefault.drop_policy(), DropPolicy::LatestOnly);
    assert_eq!(RdpOutputEvent::PointerHidden.drop_policy(), DropPolicy::LatestOnly);
    assert_eq!(
        RdpOutputEvent::PointerPosition { x: 0, y: 0 }.drop_policy(),
        DropPolicy::LatestOnly
    );
    assert_eq!(RdpOutputEvent::Connected.drop_policy(), DropPolicy::MustDeliver);
    assert_eq!(RdpOutputEvent::LoginComplete.drop_policy(), DropPolicy::MustDeliver);
    assert_eq!(RdpOutputEvent::AutoReconnected.drop_policy(), DropPolicy::MustDeliver);
    // A `DesktopUpdate` is a diff against the prior frame, not a full snapshot like `Image`:
    // it must never be dropped in favor of a newer one, or that region's pixels would be lost.
    let update = DesktopUpdate::new(
        vec![0u32],
        NonZeroU16::new(1).unwrap(),
        NonZeroU16::new(1).unwrap(),
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
    )
    .expect("valid update");
    assert_eq!(
        RdpOutputEvent::DesktopUpdate(update).drop_policy(),
        DropPolicy::MustDeliver
    );
}

// oracle: mutant a client that drops the connect-time measurement or changes it on the way to the output channel
#[tokio::test]
async fn connect_time_network_characteristics_are_delivered_on_activation() {
    use ironrdp_client::__test_send_connect_time_network_characteristics;
    use ironrdp_connector::NetworkCharacteristics;
    use tokio::sync::watch;

    let (output_sender, mut output_receiver) = output_channel(1);
    let (_close_sender, mut close_receiver) = watch::channel(false);

    assert!(
        __test_send_connect_time_network_characteristics(
            &output_sender,
            NetworkCharacteristics {
                base_rtt_ms: Some(3),
                bandwidth_kbps: Some(10_000),
                average_rtt_ms: 4,
            },
            &mut close_receiver,
        )
        .await
    );
    assert!(matches!(
        output_receiver.recv().await,
        Some(RdpOutputEvent::NetworkCharacteristics {
            base_rtt_ms: Some(3),
            bandwidth_kbps: Some(10_000),
            average_rtt_ms: 4,
        })
    ));
}

/// A burst of `LatestOnly` sends must never block, and the receiver must see
/// only the newest value, not every intermediate one.
#[tokio::test]
async fn latest_only_send_never_blocks_and_drops_stale_values() {
    // Capacity 1 so a burst would immediately fill (and block on) a plain mpsc.
    let (sender, mut receiver) = output_channel(1);

    for width in 1..=50u16 {
        // `try_send` proves this never blocks even without an executing consumer.
        sender.try_send(image_event(width)).expect("LatestOnly never fails");
    }

    let RdpOutputEvent::Image { width, .. } = receiver.recv().await.expect("a value was sent") else {
        panic!("expected Image");
    };
    assert_eq!(width.get(), 50, "receiver must observe only the newest Image");
}

/// Different `LatestOnly` variants occupy independent slots: a burst of Image
/// updates must not clobber a pending PointerPosition update, or vice versa.
#[tokio::test]
async fn latest_only_variants_are_independent() {
    let (sender, mut receiver) = output_channel(1);

    sender
        .send(RdpOutputEvent::PointerPosition { x: 10, y: 20 })
        .await
        .unwrap();
    sender.send(image_event(7)).await.unwrap();

    let mut saw_image = false;
    let mut saw_pointer = false;
    for _ in 0..2 {
        match receiver.recv().await.expect("a value was sent") {
            RdpOutputEvent::Image { width, .. } => {
                assert_eq!(width.get(), 7);
                saw_image = true;
            }
            RdpOutputEvent::PointerPosition { x, y } => {
                assert_eq!((x, y), (10, 20));
                saw_pointer = true;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(
        saw_image && saw_pointer,
        "both variants must be delivered independently"
    );
}

/// `Connected` and a `DesktopUpdate` must arrive in send order: a desktop update produced after
/// activation must never be observed by a consumer before `Connected`, which would let the UI
/// present a frame while still reporting the pre-connection state.
#[tokio::test]
async fn desktop_update_is_ordered_after_connected() {
    let (sender, mut receiver) = output_channel(32);

    sender.send(RdpOutputEvent::Connected).await.unwrap();
    let update = DesktopUpdate::new(
        vec![0u32],
        NonZeroU16::new(1).unwrap(),
        NonZeroU16::new(1).unwrap(),
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
    )
    .expect("valid update");
    sender.send(RdpOutputEvent::DesktopUpdate(update)).await.unwrap();

    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Connected)));
    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::DesktopUpdate(_))));
}

/// `MustDeliver` events keep backpressuring a full channel exactly like a
/// plain bounded `mpsc::Sender` would.
#[tokio::test]
async fn must_deliver_backpressures_on_a_full_channel() {
    let (sender, mut receiver) = output_channel(1);

    sender.send(RdpOutputEvent::Connected).await.unwrap();
    // The channel (capacity 1) is now full; a second MustDeliver send must block
    // until the first is drained, not silently drop or reorder.
    let send_second = tokio::spawn({
        let sender = sender.clone();
        async move {
            sender.send(RdpOutputEvent::LoginComplete).await.unwrap();
        }
    });

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !send_second.is_finished(),
        "second MustDeliver send must still be blocked"
    );

    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Connected)));
    send_second.await.unwrap();
    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::LoginComplete)));
}

/// A `LatestOnly` send must never block even while a `MustDeliver` send is
/// backpressured on the same channel. Delivery order favors the pending
/// `MustDeliver` event once it is queued: `recv()` checks for one
/// unconditionally before waiting on anything else, so it comes out first
/// regardless of what `LatestOnly` traffic arrived after it.
#[tokio::test]
async fn latest_only_send_does_not_block_behind_a_full_must_deliver_channel() {
    let (sender, mut receiver) = output_channel(1);

    sender.send(RdpOutputEvent::Connected).await.unwrap();
    // Channel is full for MustDeliver; a LatestOnly send must still succeed immediately.
    sender
        .try_send(image_event(3))
        .expect("LatestOnly must not be blocked by a full MustDeliver channel");

    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Connected)));
    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Image { .. })));
}

/// `PointerDefault`/`PointerHidden`/`PointerBitmap` are alternative values of
/// one logical cursor-appearance state, not independent axes. Sending an older
/// appearance and then a newer one before either is received must deliver only
/// the newer one, never let the older one arrive after it.
#[tokio::test]
async fn pointer_appearance_variants_share_one_slot_newest_wins() {
    let (sender, mut receiver) = output_channel(1);

    sender.send(pointer_bitmap(1)).await.unwrap();
    sender.send(RdpOutputEvent::PointerHidden).await.unwrap();

    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::PointerHidden)));

    // And the reverse order.
    sender.send(RdpOutputEvent::PointerHidden).await.unwrap();
    sender.send(pointer_bitmap(2)).await.unwrap();

    match receiver.recv().await {
        Some(RdpOutputEvent::PointerBitmap(pointer)) => assert_eq!(pointer.hotspot_x, 2),
        other => panic!("expected the newer PointerBitmap, got {other:?}"),
    }
}

/// A sustained burst of `LatestOnly` traffic must never starve a pending
/// `MustDeliver` event: `recv()` must return it promptly, not only once the
/// burst happens to stop.
#[tokio::test]
async fn must_deliver_is_not_starved_by_sustained_latest_only_traffic() {
    let (sender, mut receiver) = output_channel(64);

    // Keep a continuous stream of Image updates flowing from another task,
    // the exact overload shape the drop policy exists to survive.
    let flooder = tokio::spawn({
        let sender = sender.clone();
        async move {
            loop {
                let _ = sender.try_send(image_event(1));
                // Yield so this task doesn't monopolize the current-thread
                // test runtime; the point is a continuous stream of ready
                // Image traffic interleaved with the receiver actually
                // running, not starving the scheduler itself.
                tokio::task::yield_now().await;
            }
        }
    });

    // Give the flood a head start so Image is already ready before recv() is
    // ever called, then queue a MustDeliver event into the middle of it.
    tokio::time::sleep(Duration::from_millis(5)).await;
    sender.send(RdpOutputEvent::Connected).await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match receiver.recv().await {
                Some(RdpOutputEvent::Connected) => return,
                Some(_) => continue,
                None => panic!("channel closed before Connected was delivered"),
            }
        }
    })
    .await;

    assert!(
        result.is_ok(),
        "Connected must not be starved by sustained Image traffic"
    );
    flooder.abort();
}

// oracle: mutant an output channel that lets a queued pointer appearance outlive a connection boundary
#[tokio::test]
async fn connection_boundary_drops_stale_pointer_appearance_and_keeps_subsequent_updates() {
    use ironrdp_client::rdp::DisplayResizeFallbackReason;

    let (sender, mut receiver) = output_channel(4);

    // Queue a pointer appearance before each boundary without consuming it first.
    sender.send(pointer_bitmap(1)).await.unwrap();
    sender
        .send(RdpOutputEvent::DisplayResizeFallback(
            DisplayResizeFallbackReason::CapabilitiesTimedOut,
        ))
        .await
        .unwrap();
    sender.send(RdpOutputEvent::Connected).await.unwrap();
    sender.send(pointer_bitmap(2)).await.unwrap();

    assert!(matches!(
        receiver.recv().await,
        Some(RdpOutputEvent::DisplayResizeFallback(_))
    ));
    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Connected)));
    match receiver.recv().await {
        Some(RdpOutputEvent::PointerBitmap(pointer)) => assert_eq!(pointer.hotspot_x, 2),
        other => panic!("expected post-connect pointer bitmap, got {other:?}"),
    }

    // A pointer appearance queued before redirect/termination must not arrive after it.
    sender.send(RdpOutputEvent::PointerHidden).await.unwrap();
    sender
        .send(RdpOutputEvent::ServerRedirected {
            target: "target.example:3389".to_owned(),
        })
        .await
        .unwrap();
    sender.send(pointer_bitmap(3)).await.unwrap();
    sender
        .send(RdpOutputEvent::Terminated(Ok(
            ironrdp_session::GracefulDisconnectReason::UserInitiated,
        )))
        .await
        .unwrap();
    drop(sender);

    assert!(matches!(
        receiver.recv().await,
        Some(RdpOutputEvent::ServerRedirected { .. })
    ));
    assert!(matches!(receiver.recv().await, Some(RdpOutputEvent::Terminated(Ok(_)))));
    assert!(
        receiver.recv().await.is_none(),
        "channel must close without delivering stale pointer appearances"
    );
}
