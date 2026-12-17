use ironrdp_pdu::codecs::rfx::OperatingMode;
use ironrdp_pdu::rdp::capability_sets::{
    CaptureFlags, Codec, CodecProperty, EntropyBits, RemoteFxContainer, RfxCaps, RfxCapset, RfxClientCapsContainer,
    RfxICap, RfxICapFlags,
};
use ironrdp_server::{RemoteFxCodec, pick_remotefx_codec};
use proptest::collection::vec;
use proptest::prelude::*;

/// A codec of the client's list: a RemoteFX codec, or `None` for a codec of another kind.
fn listed_codec(id: u8, codec: Option<RemoteFxCodec>) -> Codec {
    match codec {
        Some(codec) => remotefx_codec(
            id,
            &[(VIDEO_MODE, EntropyBits::Rlgr3)],
            codec == RemoteFxCodec::ImageRemoteFx,
        ),
        None => Codec {
            id,
            property: CodecProperty::Ignore,
        },
    }
}

/// Client codec lists with distinct codec ids, each with a shuffled copy.
fn codec_lists() -> impl Strategy<Value = (Vec<Codec>, Vec<Codec>)> {
    let kind = prop_oneof![
        Just(Some(RemoteFxCodec::RemoteFx)),
        Just(Some(RemoteFxCodec::ImageRemoteFx)),
        Just(None),
    ];
    vec(kind, 0..6).prop_flat_map(|kinds| {
        let codecs: Vec<Codec> = (1u8..).zip(kinds).map(|(id, codec)| listed_codec(id, codec)).collect();
        (Just(codecs.clone()), Just(codecs).prop_shuffle())
    })
}

fn lists(codecs: &[Codec], codec: RemoteFxCodec) -> bool {
    codecs.iter().any(|c| match &c.property {
        CodecProperty::RemoteFx(_) => codec == RemoteFxCodec::RemoteFx,
        CodecProperty::ImageRemoteFx(_) => codec == RemoteFxCodec::ImageRemoteFx,
        _ => false,
    })
}

fn picked_codec(codecs: &[Codec], remote_fx: bool, image_remote_fx: bool) -> Option<RemoteFxCodec> {
    pick_remotefx_codec(None, codecs, remote_fx, image_remote_fx).map(|(_, _, codec, _)| codec)
}

// oracle: reference Windows App msrdc 1.2.7430 (disconnects on the second video-mode RemoteFX frame), so ImageRemoteFX
// wins
// mutant: the picked codec follows the client's codec order, or a codec the server does not enable is picked
#[test]
fn image_remotefx_wins_over_remotefx_in_any_order() {
    proptest!(|(
        (codecs, shuffled) in codec_lists(),
        remote_fx in any::<bool>(),
        image_remote_fx in any::<bool>(),
    )| {
        let expected = if image_remote_fx && lists(&codecs, RemoteFxCodec::ImageRemoteFx) {
            Some(RemoteFxCodec::ImageRemoteFx)
        } else if remote_fx && lists(&codecs, RemoteFxCodec::RemoteFx) {
            Some(RemoteFxCodec::RemoteFx)
        } else {
            None
        };
        prop_assert_eq!(picked_codec(&codecs, remote_fx, image_remote_fx), expected);
        prop_assert_eq!(picked_codec(&shuffled, remote_fx, image_remote_fx), expected);
    });
}

fn remotefx_codec(id: u8, icaps: &[(RfxICapFlags, EntropyBits)], image: bool) -> Codec {
    let caps = RfxClientCapsContainer {
        capture_flags: CaptureFlags::empty(),
        caps_data: RfxCaps(RfxCapset(
            icaps
                .iter()
                .map(|&(flags, entropy_bits)| RfxICap { flags, entropy_bits })
                .collect(),
        )),
    };
    let property = if image {
        CodecProperty::ImageRemoteFx(RemoteFxContainer::ClientContainer(caps))
    } else {
        CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(caps))
    };
    Codec { id, property }
}

const IMAGE_MODE: RfxICapFlags = RfxICapFlags::CODEC_MODE;
const VIDEO_MODE: RfxICapFlags = RfxICapFlags::empty();

// oracle: contract pick_remotefx_codec (ImageRemoteFX outranks RemoteFX whenever the server enables both, a server
// choice: either codec suits msrdc when both are in image mode)
// mutant: a RemoteFX capability with CODEC_MODE outranks ImageRemoteFX
#[test]
fn image_remotefx_wins_over_remotefx_in_image_mode() {
    let remotefx = remotefx_codec(3, &[(IMAGE_MODE, EntropyBits::Rlgr3)], false);
    let image = remotefx_codec(5, &[(IMAGE_MODE, EntropyBits::Rlgr3)], true);
    assert_eq!(
        pick_remotefx_codec(None, &[remotefx, image], true, true),
        Some((
            EntropyBits::Rlgr3,
            5,
            RemoteFxCodec::ImageRemoteFx,
            OperatingMode::IMAGE_MODE
        ))
    );
}

// oracle: spec MS-RDPRFX §3.1.5.1 (the picked TS_RFX_ICAP sets the operational mode: CODEC_MODE means image mode) and
// §2.2.1.1.1.1.1 (CODEC_MODE: the decoder supports image mode only)
// mutant: a RemoteFX codec whose capabilities all set CODEC_MODE is dropped, or served in video mode
#[test]
fn remotefx_that_asks_for_image_mode_runs_in_image_mode() {
    let remotefx = remotefx_codec(3, &[(IMAGE_MODE, EntropyBits::Rlgr3)], false);
    assert_eq!(
        pick_remotefx_codec(None, &[remotefx], true, true),
        Some((
            EntropyBits::Rlgr3,
            3,
            RemoteFxCodec::RemoteFx,
            OperatingMode::IMAGE_MODE
        ))
    );
}

// oracle: spec MS-RDPRFX §3.1.5.1 (the operational mode and entropy algorithm both come from the picked TS_RFX_ICAP)
// mutant: the mode taken from another capability than the one that supplies the entropy coder
#[rstest::rstest]
#[case::video_mode_capability(EntropyBits::Rlgr3, OperatingMode::empty())]
#[case::image_mode_capability(EntropyBits::Rlgr1, OperatingMode::IMAGE_MODE)]
fn remotefx_mode_follows_the_picked_capability(#[case] preferred: EntropyBits, #[case] mode: OperatingMode) {
    let mixed = remotefx_codec(
        3,
        &[(IMAGE_MODE, EntropyBits::Rlgr1), (VIDEO_MODE, EntropyBits::Rlgr3)],
        false,
    );
    assert_eq!(
        pick_remotefx_codec(Some(preferred), &[mixed], true, false),
        Some((preferred, 3, RemoteFxCodec::RemoteFx, mode))
    );
}

// oracle: contract pick_remotefx_codec (any capability of the picked entropy coder with CODEC_MODE makes it image mode,
// whatever the order); spec MS-RDPRFX §2.2.1.1.1.1.1 (CODEC_MODE: the decoder supports image mode only)
// mutant: the mode taken from the first or last capability of the entropy coder
#[rstest::rstest]
#[case::image_mode_first(IMAGE_MODE, VIDEO_MODE)]
#[case::video_mode_first(VIDEO_MODE, IMAGE_MODE)]
fn remotefx_capabilities_of_one_entropy_coder_agree_on_image_mode(
    #[case] first: RfxICapFlags,
    #[case] second: RfxICapFlags,
) {
    let remotefx = remotefx_codec(3, &[(first, EntropyBits::Rlgr3), (second, EntropyBits::Rlgr3)], false);
    assert_eq!(
        pick_remotefx_codec(None, &[remotefx], true, false),
        Some((
            EntropyBits::Rlgr3,
            3,
            RemoteFxCodec::RemoteFx,
            OperatingMode::IMAGE_MODE
        ))
    );
}

// oracle: spec MS-RDPBCGR §2.2.7.2.10.1.1 (CODEC_GUID_IMAGE_REMOTEFX is the RemoteFX codec operating in image mode)
// mutant: an ImageRemoteFX capability without CODEC_MODE served in video mode
#[test]
fn image_remotefx_stays_in_image_mode() {
    let image = remotefx_codec(5, &[(VIDEO_MODE, EntropyBits::Rlgr3)], true);
    assert_eq!(
        pick_remotefx_codec(None, &[image], true, true),
        Some((
            EntropyBits::Rlgr3,
            5,
            RemoteFxCodec::ImageRemoteFx,
            OperatingMode::IMAGE_MODE
        ))
    );
}
