//! Round trips of the RemoteFX Progressive upgrade pass.
//!
//! The encoder side is [MS-RDPEGFX] 3.2.8.1.5.2 and the decoder side is 3.3.8.2.1.2.
//! A tile sent as a first pass plus upgrade passes has to reach the same coefficients as the tile sent in one pass.

use ironrdp_graphics::progressive::{
    COEFFICIENTS_PER_COMPONENT, TileState, decode_first_pass, decode_upgrade_pass, encode_first_pass,
    encode_upgrade_pass, progressive_quantize, rgba_to_ycbcr,
};
use ironrdp_graphics::{rlgr, subband_reconstruction};
use ironrdp_pdu::codecs::rfx::EntropyAlgorithm;
use ironrdp_pdu::codecs::rfx::progressive::ComponentCodecQuant;
use proptest::prelude::*;
use rstest::rstest;

const TILE_PIXELS: usize = 64 * 64;

/// A base quantization that leaves the coefficients unscaled, so that a decoded first pass is `DecDwtQ` itself.
const UNSCALED_BASE_QUANT: ComponentCodecQuant = uniform_quant(6);

const fn uniform_quant(value: u8) -> ComponentCodecQuant {
    quant_per_level(value, value, value, value)
}

const fn quant_per_level(level1: u8, level2: u8, level3: u8, ll3: u8) -> ComponentCodecQuant {
    ComponentCodecQuant {
        ll3,
        hl3: level3,
        lh3: level3,
        hh3: level3,
        hl2: level2,
        lh2: level2,
        hh2: level2,
        hl1: level1,
        lh1: level1,
        hh1: level1,
    }
}

/// Builds a quantization from values in [`ComponentCodecQuant::for_band`] order.
fn quant_from_bands(bands: [u8; 10]) -> ComponentCodecQuant {
    ComponentCodecQuant {
        hl1: bands[0],
        lh1: bands[1],
        hh1: bands[2],
        hl2: bands[3],
        lh2: bands[4],
        hh2: bands[5],
        hl3: bands[6],
        lh3: bands[7],
        hh3: bands[8],
        ll3: bands[9],
    }
}

/// Index of the first LL3 coefficient, which is the last band in both DWT layouts.
fn ll3_offset(use_reduce_extrapolate: bool) -> usize {
    if use_reduce_extrapolate {
        COEFFICIENTS_PER_COMPONENT - 9 * 9
    } else {
        COEFFICIENTS_PER_COMPONENT - 8 * 8
    }
}

/// What a decoder holds for one component of a tile between passes.
struct DecodedComponent {
    coefficients: Vec<i16>,
    sign: Vec<i8>,
    prog_quant: ComponentCodecQuant,
}

impl DecodedComponent {
    /// Sends `dwtq` as a first pass at `prog_quant` and decodes it.
    fn first_pass(dwtq: &[i16], prog_quant: ComponentCodecQuant, use_reduce_extrapolate: bool) -> Self {
        let mut quantized = dwtq.to_vec();
        progressive_quantize(&mut quantized, &prog_quant, use_reduce_extrapolate);
        subband_reconstruction::encode(&mut quantized[ll3_offset(use_reduce_extrapolate)..]);

        let mut stream = vec![0; 1 << 18];
        let len = rlgr::encode(EntropyAlgorithm::Rlgr1, &quantized, &mut stream).expect("RLGR1 encode");

        let mut coefficients = vec![0; COEFFICIENTS_PER_COMPONENT];
        let mut sign = vec![0; COEFFICIENTS_PER_COMPONENT];
        decode_first_pass(
            &stream[..len],
            &UNSCALED_BASE_QUANT,
            &prog_quant,
            use_reduce_extrapolate,
            &mut coefficients,
            &mut sign,
        )
        .expect("first pass decode");

        Self {
            coefficients,
            sign,
            prog_quant,
        }
    }

    /// Sends an upgrade pass that refines this state toward `dwtq` at `target` and decodes it.
    fn upgrade(&mut self, dwtq: &[i16], target: ComponentCodecQuant, use_reduce_extrapolate: bool) {
        let (srl_data, raw_data) = encode_upgrade_pass(
            dwtq,
            &self.coefficients,
            &self.prog_quant,
            &target,
            &self.sign,
            use_reduce_extrapolate,
        )
        .expect("upgrade pass encode");

        decode_upgrade_pass(
            &srl_data,
            &raw_data,
            &self.prog_quant,
            &target,
            use_reduce_extrapolate,
            &mut self.coefficients,
            &mut self.sign,
        )
        .expect("upgrade pass decode");

        self.prog_quant = target;
    }
}

/// Sends `dwtq` through `ladder` and checks every stage against a first pass sent directly at that stage.
///
/// The last stage of `ladder` must be [`ComponentCodecQuant::LOSSLESS`], where the result is `dwtq` itself.
fn assert_ladder_matches_single_pass(dwtq: &[i16], ladder: &[ComponentCodecQuant], use_reduce_extrapolate: bool) {
    let mut decoded = DecodedComponent::first_pass(dwtq, ladder[0], use_reduce_extrapolate);

    for target in &ladder[1..] {
        decoded.upgrade(dwtq, *target, use_reduce_extrapolate);

        let single_pass = DecodedComponent::first_pass(dwtq, *target, use_reduce_extrapolate);
        assert_eq!(decoded.coefficients, single_pass.coefficients, "at {target:?}");
    }

    assert_eq!(decoded.prog_quant, ComponentCodecQuant::LOSSLESS);
    assert_eq!(decoded.coefficients, dwtq);
}

/// A negative coefficient that the first pass truncated to zero gets its first bits from the SRL stream.
///
/// The value follows the rounding of [MS-RDPEGFX] 3.1.8.1.3, toward zero: -13 is -3 at bit position 2.
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (a coefficient outside LL3 is quantized toward zero, so -13 is -3 at bit
// position 2, which the decoder holds as -3 << 2 = -12, and it is 0 at bit position 4)
// oracle: spec MS-RDPEGFX §3.3.8.2.1.2 (an SRL value is added to the held coefficient at the weight of the bit
// position, and a negative one sets the sign state to negative)
#[rstest]
fn upgrade_refines_negative_coefficient_first_sent_as_zero(#[values(false, true)] use_reduce_extrapolate: bool) {
    let mut dwtq = vec![0; COEFFICIENTS_PER_COMPONENT];
    dwtq[0] = -13;

    let mut decoded = DecodedComponent::first_pass(&dwtq, quant_per_level(4, 0, 0, 0), use_reduce_extrapolate);
    assert_eq!(decoded.coefficients[0], 0);
    assert_eq!(decoded.sign[0], 0);

    decoded.upgrade(&dwtq, quant_per_level(2, 0, 0, 0), use_reduce_extrapolate);
    assert_eq!(decoded.coefficients[0], -12);
    assert_eq!(decoded.sign[0], -1);

    decoded.upgrade(&dwtq, ComponentCodecQuant::LOSSLESS, use_reduce_extrapolate);
    assert_eq!(decoded.coefficients, dwtq);
}

/// A negative LL3 coefficient is refined upward, because the first pass rounds LL3 toward negative infinity
/// ([MS-RDPEGFX] 3.1.8.1.3) and the decoder always adds the raw LL3 bits (3.3.8.2.1.2).
///
/// Each case lists the LL3 bit position of every pass and the value the decoder holds after it.
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (LL3 is quantized toward negative infinity, ProgQ-LL = SB >> BitPos, so the
// decoder holds the shifted value shifted back: -13 is -16 at bit position 2, -14 at 1 and -13 at 0)
// oracle: spec MS-RDPEGFX §3.3.8.2.1.2 (the LL3 bits of an upgrade pass are always added to the held coefficient)
#[rstest]
#[case::one_upgrade(&[(2, -16), (0, -13)])]
#[case::two_upgrades(&[(3, -16), (1, -14), (0, -13)])]
#[case::three_upgrades(&[(8, -256), (4, -208), (2, -204), (0, -201)])]
fn upgrade_refines_negative_ll3_coefficient(
    #[case] passes: &[(u8, i16)],
    #[values(false, true)] use_reduce_extrapolate: bool,
) {
    let ll3 = ll3_offset(use_reduce_extrapolate);
    let mut dwtq = vec![0; COEFFICIENTS_PER_COMPONENT];
    dwtq[ll3] = passes[passes.len() - 1].1;

    let (first_bit_pos, first_value) = passes[0];
    let mut decoded =
        DecodedComponent::first_pass(&dwtq, quant_per_level(0, 0, 0, first_bit_pos), use_reduce_extrapolate);
    assert_eq!(decoded.coefficients[ll3], first_value);

    for &(bit_pos, value) in &passes[1..] {
        decoded.upgrade(&dwtq, quant_per_level(0, 0, 0, bit_pos), use_reduce_extrapolate);
        assert_eq!(decoded.coefficients[ll3], value, "at bit position {bit_pos}");
    }

    assert_eq!(decoded.coefficients, dwtq);
}

/// A whole LL3 band of negative values, as a dark tile has, refined by two upgrade passes that both lower the
/// LL3 bit position.
// oracle: spec MS-RDPEGFX §3.2.8.1.5.2 (an upgrade pass takes the decoder to DTS = UpgradeQ(PrevC, TargetC) *
// PQF(TargetC), the tile quantized at the target bit position, which is what a first pass sent there holds)
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (BitPos is 0 at 100%, so the quantized value is the sub-band value itself and
// the last stage returns the input)
#[test]
fn upgrade_passes_refine_negative_ll3_band() {
    proptest!(|(
        ll3_values in proptest::collection::vec(-2048i16..0, 9 * 9),
        (first, middle) in (2u8..=8).prop_flat_map(|first| (Just(first), 1..first)),
        use_reduce_extrapolate in any::<bool>(),
    )| {
        let mut dwtq = vec![0; COEFFICIENTS_PER_COMPONENT];
        let band = &mut dwtq[ll3_offset(use_reduce_extrapolate)..];
        let len = band.len();
        band.copy_from_slice(&ll3_values[..len]);

        let ladder = [
            quant_per_level(0, 0, 0, first),
            quant_per_level(0, 0, 0, middle),
            ComponentCodecQuant::LOSSLESS,
        ];

        assert_ladder_matches_single_pass(&dwtq, &ladder, use_reduce_extrapolate);
    });
}

/// Every band holds positive, negative and zero values on both sides of each stage's step.
// oracle: spec MS-RDPEGFX §3.2.8.1.5.2 (an upgrade pass takes the decoder to DTS = UpgradeQ(PrevC, TargetC) *
// PQF(TargetC), the tile quantized at the target bit position, which is what a first pass sent there holds)
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (BitPos is 0 at 100%, so the quantized value is the sub-band value itself and
// the last stage returns the input)
#[rstest]
fn upgrade_refines_bands_of_mixed_sign(#[values(false, true)] use_reduce_extrapolate: bool) {
    const PATTERN: [i16; 16] = [-100, 100, -13, 13, -1, 1, 0, -7, 7, -64, 64, -15, 15, -16, 16, 0];

    let dwtq: Vec<i16> = PATTERN
        .iter()
        .copied()
        .cycle()
        .take(COEFFICIENTS_PER_COMPONENT)
        .collect();
    let ladder = [
        uniform_quant(4),
        uniform_quant(2),
        uniform_quant(1),
        ComponentCodecQuant::LOSSLESS,
    ];

    assert_ladder_matches_single_pass(&dwtq, &ladder, use_reduce_extrapolate);
}

fn coefficient_strategy() -> impl Strategy<Value = i16> {
    prop_oneof![
        4 => Just(0i16),
        3 => -15i16..=15,
        1 => -512i16..=511,
    ]
}

/// A three-stage ladder with independent bit positions per band, ending at full quality.
fn ladder_strategy() -> impl Strategy<Value = [ComponentCodecQuant; 3]> {
    proptest::array::uniform10((0u8..=8, 0u8..=8)).prop_map(|bands| {
        [
            quant_from_bands(bands.map(|(a, b)| a.max(b))),
            quant_from_bands(bands.map(|(a, b)| a.min(b))),
            ComponentCodecQuant::LOSSLESS,
        ]
    })
}

// oracle: spec MS-RDPEGFX §3.2.8.1.5.2 (an upgrade pass takes the decoder to DTS = UpgradeQ(PrevC, TargetC) *
// PQF(TargetC), the tile quantized at the target bit position, which is what a first pass sent there holds)
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (BitPos is 0 at 100%, so the quantized value is the sub-band value itself and
// the last stage returns the input)
#[test]
fn upgrade_passes_reach_the_single_pass_coefficients() {
    proptest!(ProptestConfig::with_cases(64), |(
        dwtq in proptest::collection::vec(coefficient_strategy(), COEFFICIENTS_PER_COMPONENT),
        ladder in ladder_strategy(),
        use_reduce_extrapolate in any::<bool>(),
    )| {
        assert_ladder_matches_single_pass(&dwtq, &ladder, use_reduce_extrapolate);
    });
}

fn flat_tile(rgb: [u8; 3]) -> Vec<u8> {
    (0..TILE_PIXELS).flat_map(|_| [rgb[0], rgb[1], rgb[2], 0xFF]).collect()
}

fn gradient_tile() -> Vec<u8> {
    (0u8..64)
        .flat_map(|row| (0u8..64).flat_map(move |col| [col * 4, row * 4, 255 - col * 2 - row, 0xFF]))
        .collect()
}

fn checkerboard_tile() -> Vec<u8> {
    (0u8..64)
        .flat_map(|row| {
            (0u8..64).flat_map(move |col| {
                if (row / 8 + col / 8) % 2 == 0 {
                    [12, 8, 20, 0xFF]
                } else {
                    [240, 250, 230, 0xFF]
                }
            })
        })
        .collect()
}

fn noise_tile() -> Vec<u8> {
    let mut state: u32 = 0x1F2E_3D4C;
    (0..TILE_PIXELS)
        .flat_map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [_, r, g, b] = state.to_le_bytes();
            [r, g, b, 0xFF]
        })
        .collect()
}

/// Whole tiles through the pixel pipeline: a first pass plus three upgrade passes ends on the coefficients of a
/// single full-quality pass, for every component.
///
/// The luma of a dark tile is negative after the level shift, so its LL3 band is negative throughout.
// oracle: spec MS-RDPEGFX §3.2.8.1.5.2 (an upgrade pass takes the decoder to DTS = UpgradeQ(PrevC, TargetC) *
// PQF(TargetC), the tile quantized at the target bit position, which is what a first pass sent there holds)
// oracle: spec MS-RDPEGFX §3.1.8.1.3 (BitPos is 0 at 100%, so the quantized value is the sub-band value itself and
// the last stage returns the input)
#[rstest]
#[case::dark(flat_tile([10, 10, 10]))]
#[case::bright(flat_tile([250, 240, 200]))]
#[case::gradient(gradient_tile())]
#[case::checkerboard(checkerboard_tile())]
#[case::noise(noise_tile())]
fn tile_sent_progressively_matches_tile_sent_in_one_pass(
    #[case] rgba: Vec<u8>,
    #[values(false, true)] use_reduce_extrapolate: bool,
) {
    let base_quant = ComponentCodecQuant {
        ll3: 6,
        hl3: 6,
        lh3: 6,
        hh3: 6,
        hl2: 7,
        lh2: 7,
        hh2: 8,
        hl1: 8,
        lh1: 8,
        hh1: 9,
    };
    let ladder = [
        quant_per_level(4, 3, 2, 2),
        quant_per_level(2, 2, 1, 1),
        quant_per_level(1, 1, 0, 0),
        ComponentCodecQuant::LOSSLESS,
    ];

    let mut components = [[0i16; COEFFICIENTS_PER_COMPONENT]; 3];
    {
        let [y, cb, cr] = &mut components;
        rgba_to_ycbcr(&rgba, y, cb, cr);
    }

    let first_pass = |prog_quant: ComponentCodecQuant| {
        let streams = components.map(|mut component| {
            let mut stream = vec![0; 1 << 16];
            let len = encode_first_pass(
                &mut component,
                &mut stream,
                &base_quant,
                &prog_quant,
                use_reduce_extrapolate,
            )
            .expect("first pass encode");
            stream.truncate(len);
            stream
        });

        let mut tile = Box::new(TileState::new());
        tile.decode_first(
            [&streams[0], &streams[1], &streams[2]],
            [&base_quant; 3],
            [prog_quant; 3],
            [0; 3],
            0,
            use_reduce_extrapolate,
        )
        .expect("first pass decode");
        tile
    };

    let single_pass = first_pass(ComponentCodecQuant::LOSSLESS);
    let mut progressive = first_pass(ladder[0]);

    for (target, quality) in ladder[1..].iter().zip(1u8..) {
        let passes: [(Vec<u8>, Vec<u8>); 3] = core::array::from_fn(|component| {
            encode_upgrade_pass(
                single_pass.components[component].coefficients(),
                progressive.components[component].coefficients(),
                &progressive.prog_quant[component],
                target,
                &progressive.components[component].sign(),
                use_reduce_extrapolate,
            )
            .expect("upgrade pass encode")
        });

        progressive
            .decode_upgrade(
                [&passes[0].0, &passes[1].0, &passes[2].0],
                [&passes[0].1, &passes[1].1, &passes[2].1],
                [*target; 3],
                quality,
            )
            .expect("upgrade pass decode");
    }

    for (progressive, single_pass) in progressive.components.iter().zip(&single_pass.components) {
        assert_eq!(progressive.coefficients(), single_pass.coefficients());
    }
}
