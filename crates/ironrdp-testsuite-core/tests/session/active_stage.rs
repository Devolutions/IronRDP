//! Regression tests for `composite_graphics_updates`, which applies EGFX compositor
//! deltas and returns both their exact regions and the union reported by `ActiveStage`.
//!
//! `ironrdp-session` builds with `[lib] test = false`, so inline `#[cfg(test)]`
//! modules there never run under `cargo test --workspace --locked`. These tests
//! live here instead so they actually execute in CI.

use std::sync::Arc;

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_session::composite_graphics_updates;
use ironrdp_session::image::DecodedImage;

// oracle: property round-trip
// oracle: regression Devolutions/IronRDP#2744 (retain the legacy termination variant)
#[test]
fn server_error_info_is_consumed_separately_from_legacy_termination() {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason, SendDataIndication};
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_pdu::rdp::headers::{
        CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
    };
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu};
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason};
    use ironrdp_svc::StaticChannelSet;

    let builder = || ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    };
    let mut stage = builder().build();
    assert_eq!(stage.take_server_error_info(), None);
    let info = ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::LogoffByUser);
    let data = encode_vec(&ShareControlHeader {
        pdu_source: 1002,
        share_id: 1,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(info)),
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
    })
    .expect("encode error info");
    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Owned(data),
    }))
    .expect("encode server frame");
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    let outputs = stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("process error info");
    assert!(matches!(
        outputs.as_slice(),
        [ActiveStageOutput::Terminate(GracefulDisconnectReason::Other(description))]
            if *description == info.description()
    ));
    assert_eq!(stage.take_server_error_info(), Some(info));
    assert_eq!(stage.take_server_error_info(), None);

    let frame = encode_vec(&X224(DisconnectProviderUltimatum {
        reason: DisconnectReason::ProviderInitiated,
    }))
    .expect("encode server ultimatum");
    let outputs = stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("process ultimatum");
    assert!(matches!(
        outputs.as_slice(),
        [ActiveStageOutput::Terminate(GracefulDisconnectReason::ServerInitiated)]
    ));
    assert_eq!(stage.take_server_error_info(), None);
    let mut next_stage = builder().build();
    assert_eq!(next_stage.take_server_error_info(), None);
}

fn update(left: u16, top: u16, right: u16, bottom: u16) -> (ExclusiveRectangle, Vec<u8>) {
    let w = usize::from(right - left);
    let h = usize::from(bottom - top);
    (
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        },
        vec![0xFF; w * h * 4],
    )
}

/// Two disjoint deltas retain their exact regions alongside the union used by
/// full-frame fallback consumers.
#[test]
fn disjoint_deltas_collapse_to_their_union() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 200, 200);

    let (region, regions) =
        composite_graphics_updates(&mut image, [update(10, 10, 20, 20), update(100, 100, 150, 150)])
            .expect("both deltas are inside the image");
    let region = region.expect("two deltas produce a region");
    assert_eq!(regions.len(), 2);

    // Exclusive right/bottom of 20 and 150 become inclusive 19 and 149.
    assert_eq!(region.left, 10);
    assert_eq!(region.top, 10);
    assert_eq!(region.right, 149);
    assert_eq!(region.bottom, 149);
}

/// Every applied delta remains available to dirty-region consumers while fallback
/// consumers receive one union.
#[test]
fn many_deltas_yield_one_region() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 512, 512);
    let updates: Vec<_> = (0..64).map(|i| update(i, i, i + 8, i + 8)).collect();

    let (region, regions) = composite_graphics_updates(&mut image, updates).expect("all deltas are inside the image");
    let region = region.expect("64 deltas produce a region");
    assert_eq!(regions.len(), 64);

    assert_eq!(region.left, 0);
    assert_eq!(region.top, 0);
    assert_eq!(region.right, 70);
    assert_eq!(region.bottom, 70);
}

/// A drain that produced nothing must not surface an update at all, so a non-EGFX
/// session sees no change in behavior.
#[test]
fn no_deltas_yield_no_region() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    assert!(
        composite_graphics_updates(&mut image, [])
            .expect("an empty drain cannot fail")
            .0
            .is_none()
    );
}

/// One delta passes through as itself rather than being widened by the accumulator.
#[test]
fn a_single_delta_is_its_own_region() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    let (region, regions) =
        composite_graphics_updates(&mut image, [update(4, 8, 12, 16)]).expect("the delta is inside the image");
    let region = region.expect("one delta produces a region");
    assert_eq!(regions.as_slice(), core::slice::from_ref(&region));

    assert_eq!(region.left, 4);
    assert_eq!(region.top, 8);
    assert_eq!(region.right, 11);
    assert_eq!(region.bottom, 15);
}

/// A delta outside the image bounds must not be folded into either result.
/// This remains a defense against pre-reset deltas and future accounting mismatches.
#[test]
fn an_out_of_bounds_delta_is_dropped_not_unioned() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    let (region, regions) =
        composite_graphics_updates(&mut image, [update(20, 20, 30, 30), update(100, 100, 149, 149)])
            .expect("the in-bounds delta succeeds");
    let region = region.expect("the in-bounds delta produces a region");
    assert_eq!(regions.as_slice(), core::slice::from_ref(&region));

    assert_eq!(
        (region.left, region.top, region.right, region.bottom),
        (20, 20, 29, 29),
        "the out-of-bounds delta must not widen the region to include the origin"
    );
}

/// When every delta is out of bounds, the drain must report no region at all, not a
/// phantom 1x1 rectangle at the origin. Before this fix, `dirty` ended up
/// `Some((0, 0, 0, 0))` in this case, contradicting the invariant
/// `no_deltas_yield_no_region` asserts for an empty drain.
#[test]
fn every_delta_out_of_bounds_yields_no_region() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    let (region, regions) = composite_graphics_updates(&mut image, [update(100, 100, 149, 149)])
        .expect("an out-of-bounds delta does not error");

    assert!(
        region.is_none(),
        "a frame where nothing was painted must not report a region, got {region:?}"
    );
    assert!(regions.is_empty());
}

/// The bounds check is `>=`, not `>`: a delta whose exclusive right/bottom equals the
/// image width/height is exactly at the edge the exclusive-to-inclusive conversion
/// turns on (an exclusive bound of `width` becomes inclusive `width - 1`, which fits).
/// This pins that edge is accepted, not dropped as if it were one pixel out of bounds.
#[test]
fn a_delta_touching_the_image_edge_is_accepted() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    let (region, regions) = composite_graphics_updates(&mut image, [update(60, 60, 64, 64)])
        .expect("a delta flush with the image edge is inside the image");
    let region = region.expect("the delta produces a region");
    assert_eq!(regions.as_slice(), core::slice::from_ref(&region));

    assert_eq!(
        (region.left, region.top, region.right, region.bottom),
        (60, 60, 63, 63),
        "an exclusive bound equal to the image dimension must convert to the last valid pixel, not be dropped"
    );
}

#[test]
fn reset_graphics_preserves_software_pointer_state() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    image.move_pointer(1, 1).expect("set pointer position");
    image
        .update_pointer(Arc::new(DecodedPointer {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap_data: vec![0xFF, 0, 0, 0xFF],
        }))
        .expect("show pointer");

    let allocation = image.data().as_ptr();
    image
        .reset_preserving_pointer(2, 2)
        .expect("reset same-size framebuffer with visible pointer");
    assert_eq!(image.data().as_ptr(), allocation);
    assert_eq!(&image.data()[12..15], &[0xFF, 0, 0]);

    image
        .reset_preserving_pointer(3, 3)
        .expect("resize with visible pointer");
    assert_eq!(&image.data()[16..19], &[0xFF, 0, 0]);

    image.hide_pointer().expect("hide pointer");
    image
        .reset_preserving_pointer(4, 4)
        .expect("resize with hidden pointer");
    assert_eq!(&image.data()[20..23], &[0, 0, 0]);
    image.show_pointer().expect("show retained pointer");
    assert_eq!(&image.data()[20..23], &[0xFF, 0, 0]);
}

// oracle: mutant that allocates for each step of a window dragged smaller, or that keeps the memory of a large desktop
#[test]
fn reset_graphics_releases_memory_only_when_most_of_it_is_unused() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 100, 100);
    let allocation = image.data().as_ptr();
    for (width, height) in [(90, 90), (80, 80), (100, 50)] {
        image
            .reset_preserving_pointer(width, height)
            .expect("make the desktop smaller");
        assert_eq!(image.data().as_ptr(), allocation, "{width}x{height}");
        assert_eq!(image.data(), vec![0; usize::from(width) * usize::from(height) * 4]);
    }

    image
        .reset_preserving_pointer(70, 70)
        .expect("make the desktop less than half as large");
    assert_eq!(image.allocated_bytes(), 70 * 70 * 4);
    assert_eq!(image.data(), [0; 70 * 70 * 4]);
}

#[test]
fn reset_graphics_clips_a_hotspot_cursor_to_one_pixel() {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    image.move_pointer(0, 0).expect("set pointer position");
    image
        .update_pointer(Arc::new(DecodedPointer {
            width: 32,
            height: 32,
            hotspot_x: 16,
            hotspot_y: 16,
            bitmap_data: vec![0xFF; 32 * 32 * 4],
        }))
        .expect("show clipped pointer");

    image
        .reset_preserving_pointer(1, 1)
        .expect("clip pointer to one-pixel framebuffer");

    assert_eq!(image.data(), &[0xFF, 0xFF, 0xFF, 0]);
}

fn pipeline_after_first_frame() -> ironrdp_egfx::client::GraphicsPipelineClient {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{
        Color, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat as GfxPixelFormat,
        ResetGraphicsPdu, SolidFillPdu, StartFramePdu, Timestamp,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;

    struct Handler;
    impl GraphicsPipelineHandler for Handler {}

    let mut gfx = GraphicsPipelineClient::new(Box::new(Handler), None);
    for pdu in [
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: 64,
            height: 32,
            monitors: Vec::new(),
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: 64,
            height: 32,
            pixel_format: GfxPixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 1,
        }),
        GfxPdu::SolidFill(SolidFillPdu {
            surface_id: 1,
            fill_pixel: Color {
                b: 0x30,
                g: 0x20,
                r: 0x10,
                xa: 0xFF,
            },
            rectangles: vec![ExclusiveRectangle {
                left: 8,
                top: 4,
                right: 24,
                bottom: 12,
            }],
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
    ] {
        gfx.process(0, &wrap_uncompressed(&encode_vec(&pdu).expect("encode PDU")))
            .expect("process PDU");
    }

    gfx
}

/// An external pipeline uses `composite_graphics_pipeline` to update the image.
/// The reset resizes the image before the frame paints it.
// oracle: spec MS-RDPEGFX 3.3.5.4 sets the fill color and 3.3.5.12 maps the completed region onto the output.
#[test]
fn composite_graphics_pipeline_follows_a_reset_then_paints_the_frame() {
    use ironrdp_session::composite_graphics_pipeline;

    let mut gfx = pipeline_after_first_frame();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    let composited = composite_graphics_pipeline(&mut gfx, &mut image).expect("composite");
    assert!(composited.reset);
    assert_eq!((image.width(), image.height()), (64, 32));
    let region = composited.region.expect("the fill changed a region");
    assert!(
        region.left <= 8 && region.top <= 4 && region.right >= 23 && region.bottom >= 11,
        "{region:?} doesn't cover the fill"
    );
    let pixel = (5 * 64 + 10) * 4;
    assert_eq!(&image.data()[pixel..pixel + 3], &[0x10, 0x20, 0x30]);

    let again = composite_graphics_pipeline(&mut gfx, &mut image).expect("composite again");
    assert!(!again.reset && again.region.is_none(), "drained output came back");
}

// oracle: spec MS-RDPEGFX §2.2.2.1 (uncompressed pixels are in left-to-right, top-to-bottom order).
// oracle: mutant copy padding from the surface into the next row or demand it after the last row.
#[test]
fn composite_graphics_pipeline_applies_strided_partial_frames() {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::pdu::{
        Codec1Type, EndFramePdu, GfxPdu, PixelFormat as GfxPixelFormat, StartFramePdu, Timestamp, WireToSurface1Pdu,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_session::composite_graphics_pipeline;

    let mut gfx = pipeline_after_first_frame();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    composite_graphics_pipeline(&mut gfx, &mut image).expect("composite first frame");

    // Mapping the surface dirtied the whole first frame.
    // The second frame has padding between rows and none after the last pixel.
    let mut expected = image.data().to_vec();
    for (y, color) in [(29, [255, 0, 0, 255]), (30, [0, 255, 0, 255]), (31, [0, 0, 255, 255])] {
        let start = (y * 64 + 61) * 4;
        expected[start..start + 12].copy_from_slice(&color.repeat(3));
    }
    for pdu in [
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 25,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 2,
        }),
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::Uncompressed,
            pixel_format: GfxPixelFormat::XRgb,
            destination_rectangle: ExclusiveRectangle {
                left: 61,
                top: 29,
                right: 64,
                bottom: 32,
            },
            // The wire carries each pixel in BGRX order.
            bitmap_data: [
                [0, 0, 255, 0].repeat(3),
                [0, 255, 0, 0].repeat(3),
                [255, 0, 0, 0].repeat(3),
            ]
            .concat(),
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }),
    ] {
        gfx.process(0, &wrap_uncompressed(&encode_vec(&pdu).expect("encode PDU")))
            .expect("process second frame");
    }
    let painted = composite_graphics_pipeline(&mut gfx, &mut image).expect("composite partial frame");
    let region = painted.region.expect("second frame has damage");
    assert_eq!((region.left, region.top, region.right, region.bottom), (61, 29, 63, 31));
    assert_eq!(image.data(), expected);
}

/// `ActiveStage` composites a registered pipeline through
/// `composite_graphics_pipeline`, then widens the first update after a reset to
/// the whole image and records each region it painted as damage.
#[test]
fn active_stage_widens_after_a_reset_and_records_damage() {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DrdynvcClient;
    use ironrdp_dvc::pdu::{
        CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu, SoftSyncChannelList, SoftSyncRequestPdu,
        SoftSyncTunnelType,
    };
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{
        Color, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat as GfxPixelFormat,
        ResetGraphicsPdu, SolidFillPdu, StartFramePdu, Timestamp,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
    use ironrdp_svc::StaticChannelSet;

    struct Handler;
    impl GraphicsPipelineHandler for Handler {}

    const DRDYNVC: u16 = 1004;
    const EGFX: u32 = 7;

    let mut channels = StaticChannelSet::new();
    channels.insert(DrdynvcClient::new().with_dynamic_channel(GraphicsPipelineClient::new(Box::new(Handler), None)));
    channels.attach_channel_id(core::any::TypeId::of::<DrdynvcClient>(), DRDYNVC);
    let mut active_stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();

    // A DRDYNVC PDU as the server sends it: one static channel chunk.
    let frame = |pdu: &DrdynvcServerPdu| {
        let pdu = encode_vec(pdu).expect("encode DRDYNVC PDU");
        let mut data = encode_vec(&ChannelPduHeader {
            length: u32::try_from(pdu.len()).expect("fits"),
            flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        })
        .expect("encode channel header");
        data.extend_from_slice(&pdu);
        encode_vec(&X224(SendDataIndication {
            initiator_id: 1002,
            channel_id: DRDYNVC,
            user_data: Cow::Owned(data),
        }))
        .expect("encode X224")
    };
    let data = |pdus: &[GfxPdu]| {
        let mut bytes = Vec::new();
        for pdu in pdus {
            bytes.extend(encode_vec(pdu).expect("encode EGFX PDU"));
        }
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(EGFX, wrap_uncompressed(&bytes))))
    };
    let gfx = |pdus: &[GfxPdu]| frame(&data(pdus));
    let fill = |frame_id, rect: ExclusiveRectangle| {
        [
            GfxPdu::StartFrame(StartFramePdu {
                timestamp: Timestamp {
                    milliseconds: 0,
                    seconds: 0,
                    minutes: 0,
                    hours: 0,
                },
                frame_id,
            }),
            GfxPdu::SolidFill(SolidFillPdu {
                surface_id: 1,
                fill_pixel: Color {
                    b: 0x30,
                    g: 0x20,
                    r: 0x10,
                    xa: 0xFF,
                },
                rectangles: vec![rect],
            }),
            GfxPdu::EndFrame(EndFramePdu { frame_id }),
        ]
    };
    let graphics_updates = |outputs: Vec<ActiveStageOutput>| -> Vec<_> {
        outputs
            .into_iter()
            .filter_map(|output| match output {
                ActiveStageOutput::GraphicsUpdate(region) => Some(region),
                _ => None,
            })
            .collect()
    };

    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    active_stage
        .process(
            &mut image,
            Action::X224,
            &frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
                EGFX,
                ironrdp_egfx::CHANNEL_NAME.to_owned(),
            ))),
            None,
        )
        .expect("open the EGFX channel");

    // oracle: MS-RDPEDISP 1.3 completes graphics-pipeline resizing by a surface reset, not Deactivate All.
    // The reset must be visible to the caller even when the server has not painted a frame yet.
    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 64,
        height: 32,
        monitors: Vec::new(),
    });
    let outputs = active_stage
        .process(&mut image, Action::X224, &gfx(core::slice::from_ref(&reset)), None)
        .expect("reset without a frame");
    assert!(
        outputs
            .iter()
            .all(|output| !matches!(output, ActiveStageOutput::DeactivateAll))
    );
    assert_eq!(active_stage.take_graphics_output_reset(), Some((64, 32)));
    assert_eq!(active_stage.take_graphics_output_reset(), None);

    let mut first = vec![
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: 64,
            height: 32,
            pixel_format: GfxPixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ];
    first.extend(fill(
        1,
        ExclusiveRectangle {
            left: 8,
            top: 4,
            right: 24,
            bottom: 12,
        },
    ));
    let updates = graphics_updates(
        active_stage
            .process(&mut image, Action::X224, &gfx(&first), None)
            .expect("first frame"),
    );
    assert_eq!((image.width(), image.height()), (64, 32));
    let [update] = updates.as_slice() else {
        panic!("one graphics update, got {updates:?}");
    };
    assert_eq!(
        (update.left, update.top, update.right, update.bottom),
        (0, 0, 63, 31),
        "the update after a reset covers the whole image"
    );

    let second = fill(
        2,
        ExclusiveRectangle {
            left: 40,
            top: 20,
            right: 48,
            bottom: 28,
        },
    );
    let updates = graphics_updates(
        active_stage
            .process(&mut image, Action::X224, &gfx(&second), None)
            .expect("second frame"),
    );
    assert_eq!(updates.len(), 1, "one graphics update, got {updates:?}");
    assert_eq!(active_stage.take_graphics_output_reset(), None);
    let damage = active_stage.take_damage_regions();
    assert!(
        damage
            .iter()
            .any(|region| (region.left, region.top, region.right, region.bottom) == (40, 20, 47, 27)),
        "the fill is recorded as damage, got {damage:?}"
    );

    // oracle: mutant only processing resets when they change the image dimensions or arrive on TCP.
    active_stage
        .enable_reliable_udp_dvc_tunnel()
        .expect("enable the tunnel");
    let tunnel = SoftSyncTunnelType::RELIABLE_UDP;
    let sync = DrdynvcServerPdu::SoftSyncRequest(SoftSyncRequestPdu::new(vec![SoftSyncChannelList::new(
        tunnel,
        vec![EGFX],
    )]));
    active_stage
        .process(&mut image, Action::X224, &frame(&sync), None)
        .expect("move the EGFX channel to reliable UDP");
    let payload = encode_vec(&data(&[reset])).expect("encode the same-size reset");
    active_stage
        .process_dvc_tunnel(&mut image, tunnel, &payload)
        .expect("deliver the reset");
    assert_eq!(active_stage.take_graphics_output_reset(), Some((64, 32)));
    assert_eq!(active_stage.take_graphics_output_reset(), None);
}

/// A frame whose H.264 picture decodes asynchronously is acknowledged and painted when the
/// session polls the pipeline after the decoder finished, not when its data arrives.
// oracle: spec MS-RDPEGFX §2.2.2.13 (the client acknowledges that all the commands of the frame were decoded)
#[test]
fn active_stage_acknowledges_an_asynchronously_decoded_frame_when_polled() {
    use std::borrow::Cow;
    use std::sync::Mutex;

    use ironrdp_core::{MonotonicInstant, decode, encode_vec};
    use ironrdp_dvc::DrdynvcClient;
    use ironrdp_dvc::pdu::{CreateRequestPdu, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::decode::{DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder};
    use ironrdp_egfx::pdu::{
        Avc420Region, Codec1Type, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu,
        PixelFormat as GfxPixelFormat, ResetGraphicsPdu, StartFramePdu, Timestamp, WireToSurface1Pdu,
        encode_avc420_bitmap_stream,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
    use ironrdp_svc::StaticChannelSet;

    struct Handler;
    impl GraphicsPipelineHandler for Handler {}

    /// Leaves each picture pending until the test sets the shared flag.
    struct Decoder(Arc<Mutex<bool>>);
    impl H264Decoder for Decoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("asynchronous only"))
        }

        fn submit(&mut self, _data: &[u8]) -> DecoderResult<DecodeStatus> {
            Ok(DecodeStatus::Pending)
        }

        fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
            let mut pixels = Vec::new();
            for _ in 0..16 * 16 {
                pixels.extend_from_slice(&[10, 20, 30, 0xFF]);
            }
            core::mem::take(&mut *self.0.lock().unwrap()).then(|| Ok(DecodedFrame::new(pixels, 16, 16).into()))
        }
    }

    const DRDYNVC: u16 = 1004;
    const EGFX: u32 = 7;

    let finished = Arc::new(Mutex::new(false));
    let mut channels = StaticChannelSet::new();
    channels.insert(DrdynvcClient::new().with_dynamic_channel(GraphicsPipelineClient::new(
        Box::new(Handler),
        Some(Box::new(Decoder(Arc::clone(&finished)))),
    )));
    channels.attach_channel_id(core::any::TypeId::of::<DrdynvcClient>(), DRDYNVC);
    let mut active_stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();

    // A DRDYNVC PDU as the server sends it: one static channel chunk.
    let frame = |pdu: &DrdynvcServerPdu| {
        let pdu = encode_vec(pdu).expect("encode DRDYNVC PDU");
        let mut data = encode_vec(&ChannelPduHeader {
            length: u32::try_from(pdu.len()).expect("fits"),
            flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        })
        .expect("encode channel header");
        data.extend_from_slice(&pdu);
        encode_vec(&X224(SendDataIndication {
            initiator_id: 1002,
            channel_id: DRDYNVC,
            user_data: Cow::Owned(data),
        }))
        .expect("encode X224")
    };
    let gfx = |pdus: &[GfxPdu]| {
        let mut bytes = Vec::new();
        for pdu in pdus {
            bytes.extend(encode_vec(pdu).expect("encode EGFX PDU"));
        }
        frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            EGFX,
            wrap_uncompressed(&bytes),
        ))))
    };
    let summary = |outputs: Vec<ActiveStageOutput>| -> (usize, usize) {
        outputs.iter().fold((0, 0), |(frames, updates), output| match output {
            ActiveStageOutput::ResponseFrame(frame) if !frame.is_empty() => (frames + 1, updates),
            ActiveStageOutput::GraphicsUpdate(_) => (frames, updates + 1),
            _ => (frames, updates),
        })
    };
    // The EGFX PDUs of a response frame: X.224, MCS Send Data Request, channel header, DRDYNVC Data.
    let sent_gfx = |frame: &[u8]| -> (u16, u32, GfxPdu) {
        let request: X224<SendDataRequest<'_>> = decode(frame).expect("an MCS Send Data Request");
        let user_data = request.0.user_data.as_ref();
        let header: ChannelPduHeader = decode(user_data).expect("a channel PDU header");
        let pdu: DrdynvcClientPdu = decode(&user_data[8..]).expect("a DRDYNVC PDU");
        let assert_whole = usize::try_from(header.length).expect("fits") == user_data.len() - 8;
        assert!(assert_whole, "one chunk");
        let DrdynvcClientPdu::Data(data) = pdu else {
            panic!("a DRDYNVC Data PDU, got {pdu:?}");
        };
        let dynamic_channel = data.channel_id();
        let DrdynvcDataPdu::Data(data) = data else {
            panic!("an unfragmented DRDYNVC Data PDU");
        };
        let gfx: GfxPdu = decode(data.data()).expect("an EGFX PDU");
        (request.0.channel_id, dynamic_channel, gfx)
    };

    let mut image = DecodedImage::new(PixelFormat::RgbA32, 16, 16);
    active_stage
        .process(
            &mut image,
            Action::X224,
            &frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
                EGFX,
                ironrdp_egfx::CHANNEL_NAME.to_owned(),
            ))),
            None,
        )
        .expect("open the EGFX channel");
    let setup = [
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: 16,
            height: 16,
            monitors: Vec::new(),
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: 16,
            height: 16,
            pixel_format: GfxPixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ];
    active_stage
        .process(&mut image, Action::X224, &gfx(&setup), None)
        .expect("surface setup");
    let h264_frame = [
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 1,
        }),
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::Avc420,
            pixel_format: GfxPixelFormat::XRgb,
            destination_rectangle: ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16,
            },
            bitmap_data: encode_avc420_bitmap_stream(&[Avc420Region::full_frame(16, 16, 22)], &[0, 0, 0, 1, 0x65]),
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
    ];

    let on_arrival = summary(
        active_stage
            .process(&mut image, Action::X224, &gfx(&h264_frame), None)
            .expect("H.264 frame"),
    );
    let polled_early = summary(
        active_stage
            .poll_graphics_pipeline(&mut image, MonotonicInstant::from_millis(0))
            .expect("early poll"),
    );
    *finished.lock().unwrap() = true;
    let polled_after = active_stage
        .poll_graphics_pipeline(&mut image, MonotonicInstant::from_millis(1))
        .expect("poll");

    assert_eq!(
        on_arrival,
        (0, 0),
        "nothing is acknowledged or painted while the picture decodes"
    );
    assert_eq!(polled_early, (0, 0));
    let [
        ActiveStageOutput::ResponseFrame(response),
        ActiveStageOutput::GraphicsUpdate(region),
    ] = polled_after.as_slice()
    else {
        panic!("a response and a graphics update, got {polled_after:?}");
    };
    let (mcs_channel, dynamic_channel, ack) = sent_gfx(response);
    assert_eq!((mcs_channel, dynamic_channel), (DRDYNVC, EGFX));
    let GfxPdu::FrameAcknowledge(ack) = ack else {
        panic!("a frame acknowledgement, got {ack:?}");
    };
    assert_eq!((ack.frame_id, ack.total_frames_decoded), (1, 1));
    assert_eq!((region.left, region.top, region.right, region.bottom), (0, 0, 15, 15));
    assert_eq!(&image.data()[..4], &[10, 20, 30, 0xFF], "the picture is in the image");
}

/// A surface the server maps to a RemoteApp window is not part of the image:
/// `composite_graphics_pipeline` hands its pixels back as a window update, once,
/// so they don't pile up in the pipeline's memory budget.
#[test]
fn composite_graphics_pipeline_takes_the_window_updates() {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{
        Color, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToWindowPdu, PixelFormat as GfxPixelFormat,
        ResetGraphicsPdu, SolidFillPdu, StartFramePdu, Timestamp,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_session::composite_graphics_pipeline;

    struct Handler;
    impl GraphicsPipelineHandler for Handler {}

    let mut gfx = GraphicsPipelineClient::new(Box::new(Handler), None);
    for pdu in [
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: 64,
            height: 32,
            monitors: Vec::new(),
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: 8,
            height: 4,
            pixel_format: GfxPixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
            surface_id: 1,
            window_id: 0x42,
            mapped_width: 4,
            mapped_height: 2,
        }),
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 1,
        }),
        GfxPdu::SolidFill(SolidFillPdu {
            surface_id: 1,
            fill_pixel: Color {
                b: 0x30,
                g: 0x20,
                r: 0x10,
                xa: 0xFF,
            },
            rectangles: vec![ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 8,
                bottom: 4,
            }],
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
    ] {
        gfx.process(0, &wrap_uncompressed(&encode_vec(&pdu).expect("encode PDU")))
            .expect("process PDU");
    }

    let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    let composited = composite_graphics_pipeline(&mut gfx, &mut image).expect("composite");
    assert!(composited.region.is_none(), "a window surface painted the image");
    // The mapping exposes its area too, so the fill may arrive as more than one update.
    assert!(!composited.window_updates.is_empty(), "no window update");
    for update in &composited.window_updates {
        assert_eq!(update.window_id, 0x42);
        // Only the mapped top-left 4x2 area of the surface reaches the window.
        assert_eq!((update.width, update.height), (4, 2));
        assert_eq!(update.data, [0x10, 0x20, 0x30, 0xFF].repeat(4 * 2));
    }

    let again = composite_graphics_pipeline(&mut gfx, &mut image).expect("composite again");
    assert!(again.window_updates.is_empty(), "drained window updates came back");
}

// VirtualBox's VRDP sends a complete 8550-byte slow-path pointer update inside an 8565-byte frame while declaring `totalLength = 24`.
// oracle: regression #1536
#[test]
fn under_declared_vrdp_pointer_reaches_active_stage() {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
    use ironrdp_svc::StaticChannelSet;
    use ironrdp_testsuite_core::rdp::{VRDP_POINTER_HEIGHT, VRDP_POINTER_WIDTH, vrdp_pointer_pdu};

    let user_data = vrdp_pointer_pdu(Point16 { x: 0, y: 0 });
    assert_eq!(user_data.len(), 8_550);
    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Owned(user_data),
    }))
    .expect("encode MCS frame");
    assert_eq!(frame.len(), 8_565);

    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    let outputs = stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("a complete VRDP pointer update must not terminate the session");
    let pointer = outputs
        .iter()
        .find_map(|output| match output {
            ActiveStageOutput::PointerBitmap(pointer) => Some(pointer),
            _ => None,
        })
        .expect("the pointer bitmap is delivered");
    assert_eq!(
        (pointer.width, pointer.height),
        (VRDP_POINTER_WIDTH, VRDP_POINTER_HEIGHT)
    );
    assert_eq!(
        pointer.bitmap_data.len(),
        usize::from(VRDP_POINTER_WIDTH) * usize::from(VRDP_POINTER_HEIGHT) * 4 /* RGBA */
    );
}

// An under-declared VRDP pointer shape update preceded by another Share Control PDU in one Send Data Indication still decodes.
// oracle: regression #1536
#[test]
fn concatenated_pdu_before_under_declared_vrdp_pointer_reaches_active_stage() {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::pointer::Point16;
    use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlHeader, ShareControlPdu};
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
    use ironrdp_svc::StaticChannelSet;
    use ironrdp_testsuite_core::rdp::{VRDP_POINTER_HEIGHT, VRDP_POINTER_WIDTH, vrdp_pointer_pdu};

    let mut user_data = encode_vec(&ShareControlHeader {
        share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
        pdu_source: 1002,
        share_id: 1,
    })
    .expect("encode DeactivateAll");
    user_data.extend(vrdp_pointer_pdu(Point16 { x: 0, y: 0 }));

    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Owned(user_data),
    }))
    .expect("encode MCS frame");

    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
    let outputs = stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("concatenated PDU followed by VRDP pointer update must decode");
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ActiveStageOutput::DeactivateAll))
    );
    assert!(outputs.iter().any(|output| matches!(
        output,
        ActiveStageOutput::PointerBitmap(pointer)
            if (pointer.width, pointer.height) == (VRDP_POINTER_WIDTH, VRDP_POINTER_HEIGHT)
    )));
}

// A self-consistent 24-byte Cached Pointer PDU concatenated with another Share Control PDU must still split into both outputs.
// oracle: spec MS-RDPBCGR §2.2.9.1.1.4.6
#[test]
fn concatenated_24_byte_cached_pointer_and_deactivate_all_both_reach_active_stage() {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::Action;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::pointer::{ColorPointerAttribute, Point16, PointerUpdateData};
    use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlHeader, ShareControlPdu};
    use ironrdp_pdu::x224::X224;
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
    use ironrdp_svc::StaticChannelSet;

    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    // Populate pointer cache slot 3 first.
    stage
        .process_pointer_update(
            &mut image,
            PointerUpdateData::Color(ColorPointerAttribute {
                cache_index: 3,
                hot_spot: Point16 { x: 0, y: 0 },
                width: 1,
                height: 1,
                xor_mask: &[0xFF, 0xFF, 0xFF, 0x00],
                and_mask: &[0x80, 0x00],
            }),
        )
        .expect("cache pointer shape");

    let mut user_data = vec![
        24, 0, // totalLength (honest 24-byte Cached Pointer PDU)
        0x17, 0, // Data PDU and protocol version
        0xEA, 0x03, // pduSource
        1, 0, 0, 0, // shareId
        0, 4, // padding and stream priority
        6, 0, // uncompressedLength
        0x1B, 0, 0, 0, // pointer PDU and compression
        7, 0, // messageType (TS_PTRMSGTYPE_CACHED)
        0, 0, // pad2Octets
        3, 0, // cacheIndex = 3
    ];
    assert_eq!(user_data.len(), 24);
    user_data.extend(
        encode_vec(&ShareControlHeader {
            share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
            pdu_source: 1002,
            share_id: 1,
        })
        .expect("encode DeactivateAll"),
    );

    let frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1003,
        user_data: Cow::Owned(user_data),
    }))
    .expect("encode MCS frame");

    let outputs = stage
        .process(&mut image, Action::X224, &frame, None)
        .expect("concatenated 24-byte Cached Pointer and DeactivateAll must both decode");
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ActiveStageOutput::PointerBitmap(pointer) if (pointer.width, pointer.height) == (1, 1)))
    );
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ActiveStageOutput::DeactivateAll))
    );
}
// oracle: regression #2499
#[test]
fn compressed_static_channel_chunks_are_decompressed_before_delivery() {
    use std::borrow::Cow;
    use std::sync::{Arc, Mutex};

    use ironrdp_bulk::{BulkCompressor, CompressionType as BulkCompressionType, flags as bulk_flags};
    use ironrdp_core::encode_vec;
    use ironrdp_pdu::gcc::ChannelName;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{Action, PduResult};
    use ironrdp_session::ActiveStageBuilder;
    use ironrdp_svc::{StaticChannelSet, SvcClientProcessor, SvcMessage, SvcProcessor};

    #[derive(Debug)]
    struct RecordingChannel {
        name: ChannelName,
        received: Arc<Mutex<Vec<u8>>>,
    }

    impl SvcProcessor for RecordingChannel {
        fn channel_name(&self) -> ChannelName {
            self.name.clone()
        }

        fn process(&mut self, _payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn process_with_context(&mut self, _context: u64, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
            *self.received.lock().unwrap() = payload.to_vec();
            Ok(Vec::new())
        }
    }

    impl SvcClientProcessor for RecordingChannel {}

    ironrdp_svc::impl_as_any!(RecordingChannel);

    let first_payload = vec![b'A'; 2048];
    let second_payload = vec![b'B'; 2048];
    let payload = [first_payload.clone(), second_payload.clone()].concat();
    let mut compressor = BulkCompressor::new(BulkCompressionType::Rdp5);
    let (first_size, first_flags) = compressor
        .compress(&first_payload)
        .expect("first payload should compress");
    assert_ne!(
        first_flags & bulk_flags::PACKET_COMPRESSED,
        0,
        "first test payload must compress"
    );
    let first_compressed = compressor.compressed_data(first_size).to_vec();
    let (second_size, second_flags) = compressor
        .compress(&second_payload)
        .expect("second payload should compress");
    assert_ne!(
        second_flags & bulk_flags::PACKET_COMPRESSED,
        0,
        "second test payload must compress"
    );
    let second_compressed = compressor.compressed_data(second_size).to_vec();

    let make_chunk = |compressed: &[u8], flags: u32, first: bool, last: bool| {
        let mut channel_flags = ChannelControlFlags::empty();
        if first {
            channel_flags |= ChannelControlFlags::FLAG_FIRST;
        }
        if last {
            channel_flags |= ChannelControlFlags::FLAG_LAST;
        }
        channel_flags |= ChannelControlFlags::from_bits_retain(
            ((flags & bulk_flags::COMPRESSION_TYPE_MASK) << 16)
                | ChannelControlFlags::PACKET_COMPRESSED.bits()
                | if flags & bulk_flags::PACKET_AT_FRONT != 0 {
                    ChannelControlFlags::PACKET_AT_FRONT.bits()
                } else {
                    0
                }
                | if flags & bulk_flags::PACKET_FLUSHED != 0 {
                    ChannelControlFlags::PACKET_FLUSHED.bits()
                } else {
                    0
                },
        );
        let mut chunk = encode_vec(&ChannelPduHeader {
            length: u32::try_from(payload.len()).unwrap(),
            flags: channel_flags,
        })
        .expect("channel header should encode");
        chunk.extend_from_slice(compressed);
        chunk
    };

    let received = Arc::new(Mutex::new(Vec::new()));
    let mut channels = StaticChannelSet::new();
    let key = channels
        .insert_dynamic(RecordingChannel {
            name: ChannelName::from_utf8("test").expect("valid channel name"),
            received: Arc::clone(&received),
        })
        .expect("insert channel");
    channels.attach_channel_id_by_key(key, 1005);

    let first_frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1005,
        user_data: Cow::Owned(make_chunk(&first_compressed, first_flags, true, false)),
    }))
    .expect("first MCS frame should encode");
    let second_frame = encode_vec(&X224(SendDataIndication {
        initiator_id: 1002,
        channel_id: 1005,
        user_data: Cow::Owned(make_chunk(&second_compressed, second_flags, false, true)),
    }))
    .expect("second MCS frame should encode");

    let mut stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: Some(CompressionType::K64),
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    stage
        .process(&mut image, Action::X224, &first_frame, None)
        .expect("first compressed static channel chunk should be accepted");
    assert!(received.lock().unwrap().is_empty());

    stage
        .process(&mut image, Action::X224, &second_frame, None)
        .expect("compressed static channel data should be decompressed");

    assert_eq!(received.lock().unwrap().as_slice(), payload.as_slice());
}
// oracle: regression #2499
#[test]
fn a_flush_only_static_channel_chunk_resets_the_decompression_history() {
    use std::borrow::Cow;
    use std::sync::{Arc, Mutex};

    use ironrdp_bulk::{BulkCompressor, CompressionType as BulkCompressionType, flags as bulk_flags};
    use ironrdp_core::encode_vec;
    use ironrdp_pdu::gcc::ChannelName;
    use ironrdp_pdu::mcs::SendDataIndication;
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{Action, PduResult};
    use ironrdp_session::ActiveStageBuilder;
    use ironrdp_svc::{StaticChannelSet, SvcClientProcessor, SvcMessage, SvcProcessor};

    #[derive(Debug)]
    struct RecordingChannel {
        name: ChannelName,
        received: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl SvcProcessor for RecordingChannel {
        fn channel_name(&self) -> ChannelName {
            self.name.clone()
        }

        fn process(&mut self, _payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn process_with_context(&mut self, _context: u64, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
            self.received.lock().unwrap().push(payload.to_vec());
            Ok(Vec::new())
        }
    }

    impl SvcClientProcessor for RecordingChannel {}

    ironrdp_svc::impl_as_any!(RecordingChannel);

    let make_chunk = |payload_len: u32, flags: ChannelControlFlags, data: &[u8]| {
        let mut chunk = encode_vec(&ChannelPduHeader {
            length: payload_len,
            flags,
        })
        .expect("channel header should encode");
        chunk.extend_from_slice(data);
        chunk
    };
    let channel_flags = |flags: u32| {
        ChannelControlFlags::from_bits_retain(
            ((flags & bulk_flags::COMPRESSION_TYPE_MASK) << 16)
                | ChannelControlFlags::PACKET_COMPRESSED.bits()
                | if flags & bulk_flags::PACKET_AT_FRONT != 0 {
                    ChannelControlFlags::PACKET_AT_FRONT.bits()
                } else {
                    0
                }
                | if flags & bulk_flags::PACKET_FLUSHED != 0 {
                    ChannelControlFlags::PACKET_FLUSHED.bits()
                } else {
                    0
                },
        )
    };

    // The sender's history holds the first payload after this chunk.
    let payload_a = vec![b'A'; 2048];
    let mut sender_a = BulkCompressor::new(BulkCompressionType::Rdp5);
    let (size_a, flags_a) = sender_a.compress(&payload_a).expect("payload A should compress");
    assert_ne!(flags_a & bulk_flags::PACKET_COMPRESSED, 0);
    let compressed_a = sender_a.compressed_data(size_a).to_vec();

    // A fresh sender compresses B against its own history. The receiver must reset
    // its history on the flush-only chunk, or B's matches resolve against A.
    let payload_b = vec![0; 2048];
    let mut sender_b = BulkCompressor::new(BulkCompressionType::Rdp5);
    let (size_b, flags_b) = sender_b.compress(&payload_b).expect("payload B should compress");
    assert_ne!(flags_b & bulk_flags::PACKET_COMPRESSED, 0);
    let compressed_b = sender_b.compressed_data(size_b).to_vec();

    let received = Arc::new(Mutex::new(Vec::new()));
    let mut channels = StaticChannelSet::new();
    let key = channels
        .insert_dynamic(RecordingChannel {
            name: ChannelName::from_utf8("test").expect("valid channel name"),
            received: Arc::clone(&received),
        })
        .expect("insert channel");
    channels.attach_channel_id_by_key(key, 1005);

    let frame = |chunk: Vec<u8>| {
        encode_vec(&X224(SendDataIndication {
            initiator_id: 1002,
            channel_id: 1005,
            user_data: Cow::Owned(chunk),
        }))
        .expect("MCS frame should encode")
    };

    let mut stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: Some(CompressionType::K64),
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);

    let first = frame(make_chunk(
        u32::try_from(payload_a.len()).unwrap(),
        channel_flags(flags_a) | ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        &compressed_a,
    ));
    let flush = frame(make_chunk(
        0,
        ChannelControlFlags::PACKET_FLUSHED | ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        &[],
    ));
    let second = frame(make_chunk(
        u32::try_from(payload_b.len()).unwrap(),
        channel_flags(flags_b) | ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        &compressed_b,
    ));

    stage
        .process(&mut image, Action::X224, &first, None)
        .expect("first compressed chunk should be accepted");
    stage
        .process(&mut image, Action::X224, &flush, None)
        .expect("flush-only chunk should be accepted");
    stage
        .process(&mut image, Action::X224, &second, None)
        .expect("compressed chunk after the history reset should decode");

    assert_eq!(
        received.lock().unwrap().as_slice(),
        &[payload_a, Vec::new(), payload_b],
        "the flush-only chunk must reset the receiver's history"
    );
}
