use std::sync::LazyLock;

use ironrdp_core::EncodeErrorKind;
use ironrdp_pdu::codecs::rfx::*;
use ironrdp_pdu::{decode, encode_vec};
use ironrdp_testsuite_core::encode_decode_test;

const SYNC_PDU_BUFFER: [u8; 12] = [
    0xc0, 0xcc, // TS_RFX_SYNC::BlockT::blockType = WBT_SYNC
    0x0c, 0x00, 0x00, 0x00, // TS_RFX_SYNC::BlockT::blockLen = 12
    0xca, 0xac, 0xcc, 0xca, // TS_RFX_SYNC::magic = WF_MAGIC
    0x00, 0x01, // TS_RFX_SYNC::version = 0x0100
];

const SYNC_PDU_BUFFER_WITH_ZERO_DATA_LENGTH: [u8; 12] = [
    0xc0, 0xcc, // TS_RFX_SYNC::BlockT::blockType = WBT_SYNC
    0x00, 0x00, 0x00, 0x00, // TS_RFX_SYNC::BlockT::blockLen = 0
    0xca, 0xac, 0xcc, 0xca, // TS_RFX_SYNC::magic = WF_MAGIC
    0x00, 0x01, // TS_RFX_SYNC::version = 0x0100
];

const SYNC_PDU_BUFFER_WITH_BIG_DATA_LENGTH: [u8; 12] = [
    0xc0, 0xcc, // TS_RFX_SYNC::BlockT::blockType = WBT_SYNC
    0xff, 0x00, 0x00, 0x00, // TS_RFX_SYNC::BlockT::blockLen = 0xff
    0xca, 0xac, 0xcc, 0xca, // TS_RFX_SYNC::magic = WF_MAGIC
    0x00, 0x01, // TS_RFX_SYNC::version = 0x0100
];

const SYNC_PDU_BUFFER_WITH_SMALL_BUFFER: [u8; 10] = [
    0xc6, 0xcc, // TS_RFX_SYNC::BlockT::blockType = WBT_REGION
    0x0c, 0x00, 0x00, 0x00, // TS_RFX_SYNC::BlockT::blockLen = 0x0c
    0x01, 0x00, 0x00, 0x00,
];

const CODEC_VERSIONS_PDU_BUFFER: [u8; 10] = [
    0xc1, 0xcc, // TS_RFX_CODEC_VERSIONS::BlockT::blockType = WBT_CODEC_VERSION
    0x0a, 0x00, 0x00, 0x00, // TS_RFX_CODEC_VERSIONS::BlockT::blockLen = 10
    0x01, // TS_RFX_CODEC_VERSIONS::numCodecs = 1
    0x01, // TS_RFX_CODEC_VERSIONS::TS_RFX_CODEC_VERSIONT::codecId = 1
    0x00, 0x01, // TS_RFX_CODEC_VERSIONS::TS_RFX_CODEC_VERSIONT::version 0x0100
];

const CHANNELS_PDU_BUFFER: [u8; 17] = [
    0xc2, 0xcc, // TS_RFX_CHANNELS::BLockT::blockType = WBT_CHANNELS
    0x11, 0x00, 0x00, 0x00, // TS_RFX_CHANNELS::BlockT::blockLen = 17
    0x02, // TS_RFX_CHANNELS::numChannels = 2
    0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::channelId = 0
    0x40, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::width = 64
    0x40, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::height = 64
    0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::channelId = 0
    0x20, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::width = 32
    0x20, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::height = 32
];

const CHANNELS_PDU_BUFFER_WITH_INVALID_DATA_LENGTH: [u8; 17] = [
    0xc2, 0xcc, // TS_RFX_CHANNELS::BLockT::blockType = WBT_CHANNELS
    0x11, 0x00, 0x00, 0x00, // TS_RFX_CHANNELS::BlockT::blockLen = 17
    0x0a, // TS_RFX_CHANNELS::numChannels = 0x0a
    0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::channelId = 0
    0x40, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::width = 64
    0x40, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::height = 64
    0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::channelId = 0
    0x20, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::width = 32
    0x20, 0x00, // TS_RFX_CHANNELS::TS_RFX_CHANNELT::height = 32
];

const CONTEXT_PDU_BUFFER: [u8; 13] = [
    0xc3, 0xcc, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockType = WBT_CONTEXT
    0x0d, 0x00, 0x00, 0x00, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockLen = 13
    0x01, // TS_RFX_CONTEXT::CodecChannelT::codecId = 1
    0xff, // TS_RFX_CONTEXT::CodecChannelT::channelId = 255
    0x00, // TS_RFX_CONTEXT::ctxId = 0
    0x40, 0x00, // TS_RFX_CONTEXT::tileSize = 64
    0x28,
    0x28, // TS_RFX_CONTEXT::properties
          // TS_RFX_CONTEXT::properties::flags = VIDEO_MODE (0)
          // TS_RFX_CONTEXT::properties::cct = COL_CONV_ICT (1)
          // TS_RFX_CONTEXT::properties::xft = CLW_XFORM_DWT_53_A (1)
          // TS_RFX_CONTEXT::properties::et = CLW_ENTROPY_RLGR3 (4)
          // TS_RFX_CONTEXT::properties::qt = SCALAR_QUANTIZATION (1)
          // TS_RFX_CONTEXT::properties::r = RESERVED
];

const CONTEXT_PDU_BUFFER_WITH_ZERO_DATA_LENGTH: [u8; 13] = [
    0xc3, 0xcc, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockType = WBT_CONTEXT
    0x01, 0x00, 0x00, 0x00, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockLen = 1
    0x01, // TS_RFX_CONTEXT::CodecChannelT::codecId = 1
    0xff, // TS_RFX_CONTEXT::CodecChannelT::channelId = 255
    0x00, // TS_RFX_CONTEXT::ctxId = 0
    0x40, 0x00, // TS_RFX_CONTEXT::tileSize = 64
    0x28, 0x28, // TS_RFX_CONTEXT::properties
];

const CONTEXT_PDU_BUFFER_WITH_BIG_DATA_LENGTH: [u8; 13] = [
    0xc3, 0xcc, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockType = WBT_CONTEXT
    0xff, 0x00, 0x00, 0x00, // TS_RFX_CONTEXT::CodecChannelT::BlockT::blockLen = 0xff
    0x01, // TS_RFX_CONTEXT::CodecChannelT::codecId = 1
    0xff, // TS_RFX_CONTEXT::CodecChannelT::channelId = 255
    0x00, // TS_RFX_CONTEXT::ctxId = 0
    0x40, 0x00, // TS_RFX_CONTEXT::tileSize = 64
    0x28, 0x28, // TS_RFX_CONTEXT::properties
];

const FRAME_BEGIN_PDU_BUFFER: [u8; 14] = [
    0xc4, 0xcc, // TS_RFX_FRAME_BEGIN::CodecChannelT::blockType = WBT_FRAME_BEGIN
    0x0e, 0x00, 0x00, 0x00, // TS_RFX_FRAME_BEGIN::CodecChannelT::blockLen = 14
    0x01, // TS_RFX_FRAME_BEGIN::CodecChannelT::codecId = 1
    0x00, // TS_RFX_FRAME_BEGIN::CodecChannelT::channelId = 0
    0x00, 0x00, 0x00, 0x00, // TS_RFX_FRAME_BEGIN::frameIdx = 0
    0x01, 0x00, // TS_RFX_FRAME_BEGIN::numRegions  = 1
];

const FRAME_END_PDU_BUFFER: [u8; 8] = [
    0xc5, 0xcc, // TS_RFX_FRAME_END::CodecChannelT::blockType = WBT_FRAME_END
    0x08, 0x00, 0x00, 0x00, // TS_FRAME_END::CodecChannelT::blockLen = 14
    0x01, // TS_FRAME_END::CodecChannelT::codecId = 1
    0x00, // TS_FRAME_END::CodecChannelT::channelId = 0
];

const REGION_PDU_BUFFER: [u8; 31] = [
    0xc6, 0xcc, // TS_RFX_REGION::CodecChannelT::blockType = WBT_REGION
    0x1f, 0x00, 0x00, 0x00, // TS_RFX_REGION::CodecChannelT::blockLen = 31
    0x01, // TS_RFX_REGION::CodecChannelT::codecId = 1
    0x00, // TS_RFX_REGION::CodecChannelT::channelId = 0
    0x01, // TS_RFX_REGION::regionFlags
    //TS_RFX_REGION::regionFlags::lrf = 1
    0x02, 0x00, // TS_RFX_REGION::numRects = 2
    0x00, 0x00, // TS_RFX_REGION::TS_RFX_RECT::x = 0
    0x00, 0x00, // TS_RFX_REGION::TS_RFX_RECT::y = 0
    0x40, 0x00, // TS_RFX_REGION::TS_RFX_RECT::width = 64
    0x40, 0x00, // TS_RFX_REGION::TS_RFX_RECT::height = 64
    0x40, 0x00, // TS_RFX_REGION::TS_RFX_RECT::x = 64
    0x40, 0x00, // TS_RFX_REGION::TS_RFX_RECT::y = 64
    0xff, 0x00, // TS_RFX_REGION::TS_RFX_RECT::width = 0xff
    0xff, 0x00, // TS_RFX_REGION::TS_RFX_RECT::height = 0xff
    0xc1, 0xca, // TS_RFX_REGION::regionType = CBT_REGION
    0x01, 0x00, // TS_RFX_REGION::numTilesets = 1
];

const TILESET_PDU_BUFFER: [u8; 82] = [
    0xc7, 0xcc, // TS_RFX_TILESET::CodecChannelT::blockType = WBT_EXTENSION
    0x52, 0x00, 0x00, 0x00, // TS_RFX_TILESET::CodecChannelT::blockLen = 82
    0x01, // TS_RFX_TILESET::codecId = 1
    0x00, // TS_RFX_TILESET::channelId = 0
    0xc2, 0xca, // TS_RFX_TILESET::subtype = CBT_TILESET
    0x00, 0x00, // TS_RFX_TILESET::idx = 0x00
    0x51, 0x50, // TS_RFX_TILESET::properties
    //TS_RFX_TILESET::properties::lt = TRUE (1)
    //TS_RFX_TILESET::properties::flags =  VIDEO_MODE (0)
    //TS_RFX_TILESET::properties::cct = COL_CONV_ICT (1)
    //TS_RFX_TILESET::properties::xft = CLW_XFORM_DWT_53_A (1)
    //TS_RFX_TILESET::properties::et = CLW_ENTROPY_RLGR3 (4)
    //TS_RFX_TILESET::properties::qt = SCALAR_QUANTIZATION (1)
    0x02, // TS_RFX_TILESET::numQuant = 2
    0x40, // TS_RFX_TILESET::tileSize = 64
    0x02, 0x00, // TS_RFX_TILESET::numTiles = 2
    0x32, 0x00, 0x00, 0x00, // TS_RFX_TILESET::tilesDataSize = 50
    0x66, 0x66, 0x77, 0x88, 0x98, // TS_RFX_TILESET::quant #1
    0x66, 0x66, 0x77, 0x88, 0x98, // TS_RFX_TILESET::quant #2
    //TS_RFX_TILESET::quantVals::LL3 = 6
    //TS_RFX_TILESET::quantVals::LH3 = 6
    //TS_RFX_TILESET::quantVals::HL3 = 6
    //TS_RFX_TILESET::quantVals::HH3 = 6
    //TS_RFX_TILESET::quantVals::LH2 = 7
    //TS_RFX_TILESET::quantVals::HL2 = 7
    //TS_RFX_TILESET::quantVals::HH2 = 8
    //TS_RFX_TILESET::quantVals::LH1 = 8
    //TS_RFX_TILESET::quantVals::HL1 = 8
    //TS_RFX_TILESET::quantVals::HH1 = 9
    // TILE #1
    0xc3, 0xca, // TS_RFX_TILE::BlockT::blockType = CBT_TILE
    0x19, 0x00, 0x00, 0x00, // TS_RFX_TILE::BlockT::blockLen = 25
    0x00, // TS_RFX_TILE::quantIdxY = 0
    0x00, // TS_RFX_TILE::quantIdxCb = 0
    0x00, // TS_RFX_TILE::quantIdxCr = 0
    0x00, 0x00, // TS_RFX_TILE::xIdx = 0
    0x00, 0x00, // TS_RFX_TILE::yIdx = 0
    0x01, 0x00, // TS_RFX_TILE::YLen = 1
    0x02, 0x00, // TS_RFX_TILE::CbLen = 2
    0x03, 0x00, // TS_RFX_TILE::CrLen = 3
    0xf0, // TS_RFX_TILE::YData
    0xf1, 0xf2, // TS_RFX_TILE::CbData
    0xf3, 0xf4, 0xf5, // TS_RFX_TILE::CrData
    // TILE #2
    0xc3, 0xca, // TS_RFX_TILE::BlockT::blockType = CBT_TILE
    0x19, 0x00, 0x00, 0x00, // TS_RFX_TILE::BlockT::blockLen = 25
    0xff, // TS_RFX_TILE::quantIdxY = 0
    0xff, // TS_RFX_TILE::quantIdxCb = 0
    0xff, // TS_RFX_TILE::quantIdxCr = 0
    0xff, 0xff, // TS_RFX_TILE::xIdx = 0
    0xff, 0xff, // TS_RFX_TILE::yIdx = 0
    0x01, 0x00, // TS_RFX_TILE::YLen = 1
    0x02, 0x00, // TS_RFX_TILE::CbLen = 2
    0x03, 0x00, // TS_RFX_TILE::CrLen = 3
    0xf6, // TS_RFX_TILE::YData
    0xf7, 0xf8, // TS_RFX_TILE::CbData
    0xf9, 0xfa, 0xfb, // TS_RFX_TILE::CrData
];

const TILE1_Y_DATA: [u8; 1] = [0xf0];

const TILE1_CB_DATA: [u8; 2] = [0xf1, 0xf2];

const TILE1_CR_DATA: [u8; 3] = [0xf3, 0xf4, 0xf5];

const TILE2_Y_DATA: [u8; 1] = [0xf6];

const TILE2_CB_DATA: [u8; 2] = [0xf7, 0xf8];

const TILE2_CR_DATA: [u8; 3] = [0xf9, 0xfa, 0xfb];

const TILESET_PDU_BUFFER_WITH_INVALID_NUMBER_OF_QUANTS: [u8; 27] = [
    0xc7, 0xcc, // TS_RFX_TILESET::CodecChannelT::blockType = WBT_EXTENSION
    0xd9, 0x03, 0x00, 0x00, // TS_RFX_TILESET::CodecChannelT::blockLen = 985
    0x01, // TS_RFX_TILESET::codecId = 1
    0x00, // TS_RFX_TILESET::channelId = 0
    0xc2, 0xca, // TS_RFX_TILESET::subtype = CBT_TILESET
    0x00, 0x00, // TS_RFX_TILESET::idx = 0x00
    0x51, 0x50, // TS_RFX_TILESET::properties
    0x0f, // TS_RFX_TILESET::numQuant = 0x0f
    0x40, // TS_RFX_TILESET::tileSize = 64
    0x01, 0x00, // TS_RFX_TILESET::numTiles = 1
    0xdf, 0x03, 0x00, 0x00, // TS_RFX_TILESET::tilesDataSize = 991
    0x66, 0x66, 0x77, 0x88, 0x98, // TS_RFX_TILESET::quantVals
];

const TILESET_PDU_BUFFER_WITH_INVALID_TILES_DATA_SIZE: [u8; 27] = [
    0xc7, 0xcc, // TS_RFX_TILESET::CodecChannelT::blockType = WBT_EXTENSION
    0xd9, 0x03, 0x00, 0x00, // TS_RFX_TILESET::CodecChannelT::blockLen = 985
    0x01, // TS_RFX_TILESET::codecId = 1
    0x00, // TS_RFX_TILESET::channelId = 0
    0xc2, 0xca, // TS_RFX_TILESET::subtype = CBT_TILESET
    0x00, 0x00, // TS_RFX_TILESET::idx = 0x00
    0x51, 0x50, // TS_RFX_TILESET::properties
    0x0f, // TS_RFX_TILESET::numQuant = 0x0f
    0x40, // TS_RFX_TILESET::tileSize = 64
    0x01, 0x00, // TS_RFX_TILESET::numTiles = 1
    0xff, 0xff, 0xff, 0xff, // TS_RFX_TILESET::tilesDataSize = 0xffff_ffff
    0x66, 0x66, 0x77, 0x88, 0x98, // TS_RFX_TILESET::quantVals
];

const SYNC_PDU: Block<'_> = Block::Sync(SyncPdu);

const CODEC_VERSIONS_PDU: Block<'_> = Block::CodecVersions(CodecVersionsPdu);

const CONTEXT_PDU: Block<'_> = Block::CodecChannel(CodecChannel::Context(ContextPdu {
    flags: OperatingMode::empty(),
    entropy_algorithm: EntropyAlgorithm::Rlgr3,
}));

const FRAME_BEGIN_PDU: Block<'_> = Block::CodecChannel(CodecChannel::FrameBegin(FrameBeginPdu {
    index: 0,
    number_of_regions: 1,
}));

const FRAME_END_PDU: Block<'_> = Block::CodecChannel(CodecChannel::FrameEnd(FrameEndPdu));

static CHANNELS_PDU: LazyLock<Block<'static>> = LazyLock::new(|| {
    Block::Channels(ChannelsPdu(vec![
        RfxChannel { width: 64, height: 64 },
        RfxChannel { width: 32, height: 32 },
    ]))
});
static REGION_PDU: LazyLock<Block<'static>> = LazyLock::new(|| {
    Block::CodecChannel(CodecChannel::Region(RegionPdu {
        rectangles: vec![
            RfxRectangle {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            RfxRectangle {
                x: 64,
                y: 64,
                width: 0xff,
                height: 0xff,
            },
        ],
    }))
});
static TILESET_PDU: LazyLock<Block<'static>> = LazyLock::new(|| {
    Block::CodecChannel(CodecChannel::TileSet(TileSetPdu {
        entropy_algorithm: EntropyAlgorithm::Rlgr3,
        quants: vec![
            Quant {
                ll3: 6,
                lh3: 6,
                hl3: 6,
                hh3: 6,
                lh2: 7,
                hl2: 7,
                hh2: 8,
                lh1: 8,
                hl1: 8,
                hh1: 9,
            };
            2
        ],
        tiles: vec![
            Tile {
                y_quant_index: 0,
                cb_quant_index: 0,
                cr_quant_index: 0,

                x: 0,
                y: 0,

                y_data: &TILE1_Y_DATA,
                cb_data: &TILE1_CB_DATA,
                cr_data: &TILE1_CR_DATA,
            },
            Tile {
                y_quant_index: 0xff,
                cb_quant_index: 0xff,
                cr_quant_index: 0xff,

                x: 0xffff,
                y: 0xffff,

                y_data: &TILE2_Y_DATA,
                cb_data: &TILE2_CB_DATA,
                cr_data: &TILE2_CR_DATA,
            },
        ],
    }))
});

#[test]
fn from_buffer_for_block_header_returns_error_on_zero_data_length() {
    decode::<Block<'_>>(SYNC_PDU_BUFFER_WITH_ZERO_DATA_LENGTH.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_for_block_header_returns_error_on_data_length_greater_then_available_data() {
    decode::<Block<'_>>(SYNC_PDU_BUFFER_WITH_BIG_DATA_LENGTH.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_for_pdu_with_codec_channel_header_returns_error_on_small_buffer() {
    decode::<Block<'_>>(SYNC_PDU_BUFFER_WITH_SMALL_BUFFER.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_returns_error_on_invalid_data_length_for_channels_pdu() {
    decode::<Block<'_>>(CHANNELS_PDU_BUFFER_WITH_INVALID_DATA_LENGTH.as_ref()).unwrap_err();
}

encode_decode_test! {
    sync: SYNC_PDU, SYNC_PDU_BUFFER;
    codec_version: CODEC_VERSIONS_PDU, CODEC_VERSIONS_PDU_BUFFER;
    channels: CHANNELS_PDU.clone(), CHANNELS_PDU_BUFFER;
    context: CONTEXT_PDU.clone(), CONTEXT_PDU_BUFFER;
    region: REGION_PDU.clone(), REGION_PDU_BUFFER;
    frame_begin: FRAME_BEGIN_PDU, FRAME_BEGIN_PDU_BUFFER;
    frame_end: FRAME_END_PDU, FRAME_END_PDU_BUFFER;
    tile_set: TILESET_PDU.clone(), TILESET_PDU_BUFFER;
}

#[test]
fn from_buffer_for_codec_channel_header_returns_error_on_zero_data_length() {
    decode::<Block<'_>>(CONTEXT_PDU_BUFFER_WITH_ZERO_DATA_LENGTH.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_for_codec_channel_header_returns_error_on_data_length_greater_then_available_data() {
    decode::<Block<'_>>(CONTEXT_PDU_BUFFER_WITH_BIG_DATA_LENGTH.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_returns_error_on_invalid_number_of_quants_for_tile_set_pdu() {
    decode::<Block<'_>>(TILESET_PDU_BUFFER_WITH_INVALID_NUMBER_OF_QUANTS.as_ref()).unwrap_err();
}

#[test]
fn from_buffer_returns_error_on_invalid_tiles_data_size_for_tile_set_pdu() {
    decode::<Block<'_>>(TILESET_PDU_BUFFER_WITH_INVALID_TILES_DATA_SIZE.as_ref()).unwrap_err();
}

#[test]
fn quant_try_new_accepts_the_full_valid_range() {
    Quant::try_new(6, 15, 6, 15, 6, 15, 6, 15, 6, 15).unwrap();
}

#[test]
fn quant_try_new_rejects_a_value_below_the_valid_range() {
    Quant::try_new(5, 6, 6, 6, 7, 7, 8, 8, 8, 9).unwrap_err();
}

#[test]
fn quant_try_new_rejects_a_value_above_the_valid_range() {
    Quant::try_new(6, 6, 6, 6, 7, 7, 8, 8, 8, 16).unwrap_err();
}

/// `try_new` is not the only way to build a [`Quant`]: its ten fields are
/// public, so a struct literal reaches [`Encode::encode`] with no validation
/// at all unless `encode` checks for itself. This value still fits its 4-bit
/// wire slot (0..16), so nothing here would panic; without the check, it
/// would encode a spec-violating value onto the wire silently.
#[test]
fn quant_encode_rejects_a_bypassed_value_below_the_valid_range() {
    let quant = Quant {
        ll3: 5,
        lh3: 6,
        hl3: 6,
        hh3: 6,
        lh2: 7,
        hl2: 7,
        hh2: 8,
        lh1: 8,
        hl1: 8,
        hh1: 9,
    };

    encode_vec(&quant).unwrap_err();
}

/// The other direction of the same gap: a value that does not fit its 4-bit
/// wire slot at all. Without the check, this panics inside
/// `bit_field::BitField::set_bits` (`value does not fit into bit range`)
/// rather than returning the `EncodeResult` the signature promises.
#[test]
fn quant_encode_rejects_a_bypassed_value_that_does_not_fit_its_wire_slot() {
    let quant = Quant {
        ll3: 6,
        lh3: 6,
        hl3: 6,
        hh3: 6,
        lh2: 7,
        hl2: 7,
        hh2: 8,
        lh1: 8,
        hl1: 8,
        hh1: 16,
    };

    encode_vec(&quant).unwrap_err();
}

/// `validate` exists for callers on the other side of the same gap: code that
/// receives a struct-literal-built [`Quant`] before it ever reaches
/// [`Encode::encode`], and needs to reject an out-of-range value before doing
/// anything with the fields itself (e.g. using one as a pixel-domain shift
/// amount, where an unchecked value is a shift-overflow panic or a masked,
/// wrong shift rather than a wire-format error).
#[test]
fn quant_validate_rejects_a_bypassed_value_out_of_range() {
    let quant = Quant {
        ll3: 6,
        lh3: 6,
        hl3: 6,
        hh3: 6,
        lh2: 7,
        hl2: 7,
        hh2: 8,
        lh1: 8,
        hl1: 8,
        hh1: 255,
    };

    quant.validate().unwrap_err();
}

#[test]
fn quant_validate_accepts_a_bypassed_value_in_range() {
    let quant = Quant {
        ll3: 6,
        lh3: 6,
        hl3: 6,
        hh3: 6,
        lh2: 7,
        hl2: 7,
        hh2: 8,
        lh1: 8,
        hl1: 8,
        hh1: 9,
    };

    quant.validate().unwrap();
}

fn progressive_region(rect_count: usize, quant_count: usize) -> progressive::ProgressiveRegion<'static> {
    progressive::ProgressiveRegion {
        tile_size: 0x40,
        rects: vec![
            RfxRectangle {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            };
            rect_count
        ],
        quant_vals: vec![progressive::ComponentCodecQuant::LOSSLESS; quant_count],
        quant_prog_vals: Vec::new(),
        flags: 0,
        tiles: Vec::new(),
    }
}

/// [MS-RDPEGFX] 2.2.4.2.1.5 limits `numQuant` to the range 0 to 7, and the decoder refuses anything above it.
/// An encoded region with eight tables would be one that the decoder of this same crate cannot read back.
// oracle: spec MS-RDPEGFX §2.2.4.2.1.5
#[test]
fn progressive_region_encode_rejects_more_than_seven_quant_tables() {
    let accepted = encode_vec(&progressive_region(1, 7)).unwrap();
    let decoded = decode::<progressive::ProgressiveRegion<'_>>(&accepted).unwrap();
    assert_eq!(decoded.quant_vals.len(), 7);

    let error = encode_vec(&progressive_region(1, 8)).unwrap_err();
    assert!(
        matches!(error.kind(), EncodeErrorKind::InvalidField { field: "numQuant", .. }),
        "unexpected error: {error}"
    );
}

/// [MS-RDPEGFX] 2.2.4.2.1.5 requires `numRects` to be greater than zero, and the decoder refuses a region without
/// rectangles.
// oracle: spec MS-RDPEGFX §2.2.4.2.1.5
#[test]
fn progressive_region_encode_rejects_a_region_without_rectangles() {
    let error = encode_vec(&progressive_region(0, 1)).unwrap_err();
    assert!(
        matches!(error.kind(), EncodeErrorKind::InvalidField { field: "numRects", .. }),
        "unexpected error: {error}"
    );
}

/// Every field of RFX_COMPONENT_CODEC_QUANT is four bits wide ([MS-RDPEGFX] 2.2.4.2.1.5.2).
/// Without the check, the upper bits of a larger value go into the neighbouring field or are lost.
// oracle: property round-trip; spec MS-RDPEGFX §2.2.4.2.1.5.2
#[test]
fn progressive_component_quant_encode_rejects_a_value_that_does_not_fit_its_wire_slot() {
    use progressive::ComponentCodecQuant;

    const LOSSLESS: ComponentCodecQuant = ComponentCodecQuant::LOSSLESS;

    let widest = ComponentCodecQuant {
        ll3: 15,
        hl3: 15,
        lh3: 15,
        hh3: 15,
        hl2: 15,
        lh2: 15,
        hh2: 15,
        hl1: 15,
        lh1: 15,
        hh1: 15,
    };
    let encoded = encode_vec(&widest).unwrap();
    assert_eq!(decode::<ComponentCodecQuant>(&encoded).unwrap(), widest);

    for (field, quant) in [
        ("ll3", ComponentCodecQuant { ll3: 16, ..LOSSLESS }),
        ("hl3", ComponentCodecQuant { hl3: 16, ..LOSSLESS }),
        ("lh3", ComponentCodecQuant { lh3: 16, ..LOSSLESS }),
        ("hh3", ComponentCodecQuant { hh3: 16, ..LOSSLESS }),
        ("hl2", ComponentCodecQuant { hl2: 16, ..LOSSLESS }),
        ("lh2", ComponentCodecQuant { lh2: 16, ..LOSSLESS }),
        ("hh2", ComponentCodecQuant { hh2: 16, ..LOSSLESS }),
        ("hl1", ComponentCodecQuant { hl1: 16, ..LOSSLESS }),
        ("lh1", ComponentCodecQuant { lh1: 16, ..LOSSLESS }),
        ("hh1", ComponentCodecQuant { hh1: 16, ..LOSSLESS }),
    ] {
        let error = encode_vec(&quant).unwrap_err();
        assert!(
            matches!(error.kind(), EncodeErrorKind::InvalidField { field: got, .. } if *got == field),
            "unexpected error for {field}: {error}"
        );
    }
}

/// Inside RFX_PROGRESSIVE_CODEC_QUANT the same structure holds the values of one progressive stage, and [MS-RDPEGFX]
/// 2.2.4.2.1.5.2 limits each of them to the range 0 to 8.
// oracle: property round-trip; spec MS-RDPEGFX §2.2.4.2.1.5.2
#[test]
fn progressive_codec_quant_encode_rejects_a_value_above_eight() {
    use progressive::{ComponentCodecQuant, ProgressiveCodecQuant};

    const LOSSLESS: ComponentCodecQuant = ComponentCodecQuant::LOSSLESS;

    let stage = |y_quant, cb_quant, cr_quant| ProgressiveCodecQuant {
        quality: 50,
        y_quant,
        cb_quant,
        cr_quant,
    };

    let largest = ComponentCodecQuant {
        ll3: 8,
        hl3: 8,
        lh3: 8,
        hh3: 8,
        hl2: 8,
        lh2: 8,
        hh2: 8,
        hl1: 8,
        lh1: 8,
        hh1: 8,
    };
    let accepted = stage(largest, largest, largest);
    let encoded = encode_vec(&accepted).unwrap();
    assert_eq!(decode::<ProgressiveCodecQuant>(&encoded).unwrap(), accepted);

    let too_large = ComponentCodecQuant { hh1: 9, ..LOSSLESS };

    for (field, quant) in [
        ("yQuantValues", stage(too_large, LOSSLESS, LOSSLESS)),
        ("cbQuantValues", stage(LOSSLESS, too_large, LOSSLESS)),
        ("crQuantValues", stage(LOSSLESS, LOSSLESS, too_large)),
    ] {
        let error = encode_vec(&quant).unwrap_err();
        assert!(
            matches!(error.kind(), EncodeErrorKind::InvalidField { field: got, .. } if *got == field),
            "unexpected error for {field}: {error}"
        );
    }
}

/// [MS-RDPEGFX] 2.2.4.2.1.5 fixes `tileSize` at 0x40, and the decoder refuses any other value.
// oracle: spec MS-RDPEGFX §2.2.4.2.1.5
#[test]
fn progressive_region_encode_rejects_a_tile_size_other_than_64() {
    let region = progressive::ProgressiveRegion {
        tile_size: 0x20,
        ..progressive_region(1, 1)
    };

    let error = encode_vec(&region).unwrap_err();
    assert!(
        matches!(error.kind(), EncodeErrorKind::InvalidField { field: "tileSize", .. }),
        "unexpected error: {error}"
    );
}

/// A tile names its quantization tables by index into the `quantVals` of its region ([MS-RDPEGFX] 2.2.4.2.1.5.3).
/// The decoder refuses an index past the last table.
// oracle: property round-trip; spec MS-RDPEGFX §2.2.4.2.1.5.3
#[test]
fn progressive_region_encode_rejects_a_tile_quant_index_past_the_last_table() {
    use progressive::{ProgressiveRegion, ProgressiveTile, TileSimple};

    let region_with_tile = |quant_idx_y, quant_idx_cb, quant_idx_cr| ProgressiveRegion {
        tiles: vec![ProgressiveTile::Simple(TileSimple {
            quant_idx_y,
            quant_idx_cb,
            quant_idx_cr,
            x_idx: 0,
            y_idx: 0,
            flags: 0,
            y_data: &[],
            cb_data: &[],
            cr_data: &[],
            tail_data: &[],
        })],
        ..progressive_region(1, 2)
    };

    let accepted = region_with_tile(1, 1, 1);
    let encoded = encode_vec(&accepted).unwrap();
    assert_eq!(decode::<ProgressiveRegion<'_>>(&encoded).unwrap(), accepted);

    for region in [
        region_with_tile(2, 0, 0),
        region_with_tile(0, 2, 0),
        region_with_tile(0, 0, 2),
    ] {
        let error = encode_vec(&region).unwrap_err();
        assert!(
            matches!(error.kind(), EncodeErrorKind::InvalidField { field: "quantIdx", .. }),
            "unexpected error: {error}"
        );
    }
}

/// [MS-RDPEGFX] 2.2.4.2.1.4 fixes `tileSize` at 0x0040, and the decoder refuses any other value.
// oracle: property round-trip; spec MS-RDPEGFX §2.2.4.2.1.4
#[test]
fn progressive_context_encode_rejects_a_tile_size_other_than_64() {
    use progressive::ProgressiveContextPdu;

    let accepted = ProgressiveContextPdu {
        context_id: 0,
        tile_size: 0x0040,
        flags: 0,
    };
    let encoded = encode_vec(&accepted).unwrap();
    assert_eq!(decode::<ProgressiveContextPdu>(&encoded).unwrap(), accepted);

    let error = encode_vec(&ProgressiveContextPdu {
        tile_size: 0x0080,
        ..accepted
    })
    .unwrap_err();
    assert!(
        matches!(error.kind(), EncodeErrorKind::InvalidField { field: "tileSize", .. }),
        "unexpected error: {error}"
    );
}
