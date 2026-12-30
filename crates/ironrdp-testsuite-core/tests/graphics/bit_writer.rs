use ironrdp_graphics::BitWriter;
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Write { n: u32, val: u32 },
    Ones { n: u32 },
}

fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..=32u32, any::<u32>()).prop_map(|(n, val)| Op::Write {
            n,
            val: val.checked_shr(32 - n).unwrap_or(0),
        }),
        (0..300u32).prop_map(|n| Op::Ones { n }),
    ]
}

/// Reference model that keeps one bit per element.
fn pack(ops: &[Op]) -> Vec<u8> {
    let mut bits = Vec::new();
    for op in ops {
        match *op {
            Op::Write { n, val } => bits.extend((0..n).rev().map(|i| (val >> i) & 1 == 1)),
            Op::Ones { n } => bits.extend(core::iter::repeat_n(true, usize::try_from(n).unwrap())),
        }
    }
    // Always eight shifts, so that a short last byte is padded with zeros on the right.
    bits.chunks(8)
        .map(|byte| (0..8).fold(0, |acc, i| (acc << 1) | u8::from(byte.get(i) == Some(&true))))
        .collect()
}

proptest! {
    /// Catches a bit lost or moved where a write crosses the internal buffer.
    /// Catches a wrong size or a panic when the output is too small.
    // oracle: reference the bit-at-a-time model above
    #[test]
    fn writes_what_a_bit_at_a_time_writer_does(ops in prop::collection::vec(any_op(), 0..60), room in 0..800usize) {
        let expected = pack(&ops);

        // Both bit values in every byte, so that a write left out shows whatever it should have written.
        let mut output = vec![0x55; room];
        let mut writer = BitWriter::new(&mut output);
        for op in ops {
            match op {
                Op::Write { n, val } => writer.write(n, val),
                Op::Ones { n } => writer.write_ones(n),
            }
        }

        prop_assert_eq!(writer.finish(), expected.len());
        let written = room.min(expected.len());
        prop_assert_eq!(&output[..written], &expected[..written]);
        prop_assert!(output[written..].iter().all(|&byte| byte == 0x55));
    }
}
