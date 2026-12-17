use ironrdp_pdu::rdp::capability_sets::{
    CaptureFlags, Codec, CodecProperty, EntropyBits, RemoteFxContainer, RfxCaps, RfxCapset, RfxClientCapsContainer,
    RfxICap, RfxICapFlags,
};
use ironrdp_server::{RemoteFxCodec, pick_remotefx_codec};
use proptest::collection::vec;
use proptest::prelude::*;

/// A codec of the client's list: a RemoteFX codec, or `None` for a codec of another kind.
fn listed_codec(id: u8, codec: Option<RemoteFxCodec>) -> Codec {
    let caps = RfxClientCapsContainer {
        capture_flags: CaptureFlags::empty(),
        caps_data: RfxCaps(RfxCapset(vec![RfxICap {
            flags: RfxICapFlags::empty(),
            entropy_bits: EntropyBits::Rlgr3,
        }])),
    };
    let property = match codec {
        Some(RemoteFxCodec::RemoteFx) => CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(caps)),
        Some(RemoteFxCodec::ImageRemoteFx) => CodecProperty::ImageRemoteFx(RemoteFxContainer::ClientContainer(caps)),
        None => CodecProperty::Ignore,
    };
    Codec { id, property }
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
    pick_remotefx_codec(None, codecs, remote_fx, image_remote_fx).map(|(_, _, codec)| codec)
}

// oracle: reference Windows App msrdc 1.2.7430 (disconnects on the second video-mode RemoteFX frame); mutant the picked codec follows the client's codec order, or a codec the server does not enable is picked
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

fn remotefx_codec(id: u8, flags: &[RfxICapFlags], image: bool) -> Codec {
    let caps = RfxClientCapsContainer {
        capture_flags: CaptureFlags::empty(),
        caps_data: RfxCaps(RfxCapset(
            flags
                .iter()
                .map(|&flags| RfxICap {
                    flags,
                    entropy_bits: EntropyBits::Rlgr3,
                })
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

// oracle: spec MS-RDPRFX §2.2.1.1.1.1.1 (CODEC_MODE set: the codec MUST operate in image mode, which CODEC_GUID_REMOTEFX is not sent in)
#[test]
fn remotefx_that_asks_for_image_mode_only_is_not_picked() {
    let image_only = remotefx_codec(3, &[RfxICapFlags::CODEC_MODE], false);
    let image = remotefx_codec(5, &[RfxICapFlags::CODEC_MODE], true);
    assert_eq!(
        pick_remotefx_codec(None, &[image_only.clone(), image], true, true).map(|(_, id, codec)| (id, codec)),
        Some((5, RemoteFxCodec::ImageRemoteFx))
    );
    assert_eq!(pick_remotefx_codec(None, &[image_only], true, true), None);
}

// oracle: spec MS-RDPRFX §2.2.1.1.1.1.1 (a capability without CODEC_MODE lets the codec operate in video mode)
#[test]
fn remotefx_picks_a_video_mode_capability_among_image_mode_ones() {
    let mixed = remotefx_codec(3, &[RfxICapFlags::CODEC_MODE, RfxICapFlags::empty()], false);
    assert_eq!(
        pick_remotefx_codec(None, &[mixed], true, true).map(|(_, id, codec)| (id, codec)),
        Some((3, RemoteFxCodec::RemoteFx))
    );
}
