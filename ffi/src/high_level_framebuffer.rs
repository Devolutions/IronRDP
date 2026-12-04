use ironrdp_client::rdp::DesktopUpdate;

pub(crate) fn copy_update(update: &DesktopUpdate, pixels: &mut [u32], stride: usize) -> Result<(), &'static str> {
    let width = usize::from(update.width().get());
    let height = usize::from(update.height().get());
    if stride < width {
        return Err("framebuffer stride is too short");
    }
    let required = (height - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(width))
        .ok_or("framebuffer size overflows")?;
    if pixels.len() < required {
        return Err("framebuffer is too short");
    }
    let region = update.region();
    let left = usize::from(region.left);
    let top = usize::from(region.top);
    let region_width = usize::from(region.right - region.left) + 1;
    for (row, source) in update.buffer().chunks_exact(region_width).enumerate() {
        let start = (top + row) * stride + left;
        pixels[start..start + region_width].copy_from_slice(source);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use ironrdp::pdu::geometry::InclusiveRectangle;
    use ironrdp_client::rdp::{DesktopUpdate, RdpOutputEvent};

    use super::copy_update;

    // oracle: mutant lose or misplace a dirty region in the caller's framebuffer
    #[test]
    fn copies_a_region_to_a_strided_framebuffer() {
        let update = DesktopUpdate::new(
            vec![1, 2, 3, 4],
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(3).unwrap(),
            InclusiveRectangle {
                left: 1,
                top: 1,
                right: 2,
                bottom: 2,
            },
        )
        .unwrap();
        let mut pixels = [9; 15];
        copy_update(&update, &mut pixels, 5).unwrap();
        assert_eq!(pixels, [9, 9, 9, 9, 9, 9, 1, 2, 9, 9, 9, 3, 4, 9, 9]);
    }

    // oracle: intent ffi/INTENT.md §copying-a-rectangle
    #[test]
    fn rejects_invalid_buffers_without_writing() {
        let update = DesktopUpdate::new(
            vec![1],
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(3).unwrap(),
            InclusiveRectangle {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
        )
        .unwrap();
        let mut pixels = [9; 12];
        assert!(copy_update(&update, &mut pixels, 3).is_err());
        assert_eq!(pixels, [9; 12]);
        assert!(copy_update(&update, &mut pixels[..11], 4).is_err());
        assert_eq!(pixels, [9; 12]);
        assert!(copy_update(&update, &mut pixels, usize::MAX).is_err());
        assert_eq!(pixels, [9; 12]);
    }

    // oracle: mutant drop queued damage or fail to refresh after a resize
    #[test]
    fn slow_consumer_receives_each_update_and_new_extent() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, mut receiver) = ironrdp_client::output_channel::output_channel(1);
            let update = |pixels, width, height, region| {
                RdpOutputEvent::DesktopUpdate(
                    DesktopUpdate::new(
                        pixels,
                        NonZeroU16::new(width).unwrap(),
                        NonZeroU16::new(height).unwrap(),
                        region,
                    )
                    .unwrap(),
                )
            };
            sender
                .send(update(
                    vec![1; 6],
                    3,
                    2,
                    InclusiveRectangle {
                        left: 0,
                        top: 0,
                        right: 2,
                        bottom: 1,
                    },
                ))
                .await
                .unwrap();
            let pending = tokio::spawn(async move {
                sender
                    .send(update(
                        vec![7],
                        3,
                        2,
                        InclusiveRectangle {
                            left: 1,
                            top: 1,
                            right: 1,
                            bottom: 1,
                        },
                    ))
                    .await
                    .unwrap();
                sender
                    .send(update(
                        vec![2; 4],
                        2,
                        2,
                        InclusiveRectangle {
                            left: 0,
                            top: 0,
                            right: 1,
                            bottom: 1,
                        },
                    ))
                    .await
                    .unwrap();
            });
            tokio::task::yield_now().await;
            assert!(!pending.is_finished());
            let Some(RdpOutputEvent::DesktopUpdate(first)) = receiver.recv().await else {
                panic!("expected initial update");
            };
            let mut pixels = [0; 6];
            copy_update(&first, &mut pixels, 3).unwrap();
            let Some(RdpOutputEvent::DesktopUpdate(second)) = receiver.recv().await else {
                panic!("expected dirty update");
            };
            copy_update(&second, &mut pixels, 3).unwrap();
            assert_eq!(pixels, [1, 1, 1, 1, 7, 1]);
            let Some(RdpOutputEvent::DesktopUpdate(resized)) = receiver.recv().await else {
                panic!("expected resized update");
            };
            let mut resized_pixels = [0; 4];
            copy_update(&resized, &mut resized_pixels, 2).unwrap();
            assert_eq!(resized_pixels, [2; 4]);
            pending.await.unwrap();
        });
    }
}
