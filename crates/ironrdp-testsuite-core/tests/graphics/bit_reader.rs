use ironrdp_graphics::BitReader;

/// Reference implementation that reads one bit at a time.
struct NaiveReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl NaiveReader<'_> {
    fn remaining(&self) -> usize {
        self.data.len() * 8 - self.pos
    }

    fn bit(&self, pos: usize) -> bool {
        self.data[pos / 8] & (0x80 >> (pos % 8)) != 0
    }

    fn read(&mut self, n: u32) -> Option<u32> {
        let n = usize::try_from(n).unwrap();
        if self.remaining() < n {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..n {
            value = (value << 1) | u32::from(self.bit(self.pos));
            self.pos += 1;
        }
        Some(value)
    }

    fn read_run(&mut self, value: bool) -> Option<usize> {
        let mut run = 0;
        while self.remaining() != 0 {
            self.pos += 1;
            if self.bit(self.pos - 1) != value {
                return Some(run);
            }
            run += 1;
        }
        None
    }

    /// The next bit, or a zero past the end.
    fn padded_bit(&mut self) -> bool {
        let value = self.remaining() != 0 && self.bit(self.pos);
        self.pos = (self.pos + 1).min(self.data.len() * 8);
        value
    }

    fn read_padded(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |value, _| (value << 1) | u32::from(self.padded_bit()))
    }

    fn read_zero_run(&mut self, limit: u32) -> u32 {
        (0..limit).find(|_| self.padded_bit()).unwrap_or(limit)
    }
}

#[test]
fn reads_are_msb_first_and_cross_byte_boundaries() {
    let mut r = BitReader::new(&[0b1010_1100, 0b0101_0011]);
    assert_eq!(r.read(1), Some(1));
    assert_eq!(r.read(3), Some(0b010));
    assert_eq!(r.read(8), Some(0b1100_0101));
    assert_eq!(r.read(4), Some(0b0011));
    assert!(r.is_empty());
}

#[test]
fn zero_bit_read_always_succeeds() {
    let mut r = BitReader::new(&[]);
    assert_eq!(r.read(0), Some(0));
    assert!(r.is_empty());
}

#[test]
fn short_read_fails_without_consuming() {
    let mut r = BitReader::new(&[0xAB]);
    assert_eq!(r.read(9), None);
    assert!(!r.is_empty());
    assert_eq!(r.read(8), Some(0xAB));
    assert_eq!(r.read(1), None);
    assert!(r.is_empty());
}

#[test]
fn reads_of_32_bits_span_refills() {
    let data: Vec<u8> = (0..12).collect();
    let mut r = BitReader::new(&data);
    assert_eq!(r.read(32), Some(0x0001_0203));
    assert_eq!(r.read(32), Some(0x0405_0607));
    assert_eq!(r.read(32), Some(0x0809_0A0B));
    assert!(r.is_empty());
}

#[test]
fn a_run_is_read_with_the_bit_that_ends_it() {
    let mut r = BitReader::new(&[0b0001_1110, 0b1110_1000]);
    assert_eq!(r.read_run(false), Some(3));
    assert_eq!(r.read_run(true), Some(3));
    assert_eq!(r.read_run(false), Some(0));
    assert_eq!(r.read_run(true), Some(2));
    assert_eq!(r.read(4), Some(0b1000));
}

#[test]
fn a_run_spans_many_refills() {
    let mut data = vec![0u8; 20];
    data.push(0b0011_0000);
    let mut r = BitReader::new(&data);
    assert_eq!(r.read_run(false), Some(20 * 8 + 2));
    assert_eq!(r.read(1), Some(1));

    let mut data = vec![0xFFu8; 20];
    data.push(0b1111_1011);
    let mut r = BitReader::new(&data);
    assert_eq!(r.read_run(true), Some(20 * 8 + 5));
    assert_eq!(r.read(1), Some(1));
}

#[test]
fn a_run_ends_exactly_at_a_buffer_boundary() {
    // A refill buffers 7 or 8 bytes, so the bit that ends the run is the first
    // one of the next buffer.
    for bytes in [7, 8] {
        let mut data = vec![0u8; bytes];
        data.push(0xC0);
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_run(false), Some(bytes * 8));
        assert_eq!(r.read(1), Some(1));
    }
}

#[test]
fn a_run_without_an_end_consumes_the_input() {
    let mut r = BitReader::new(&[0, 0, 0]);
    assert_eq!(r.read_run(false), None);
    assert!(r.is_empty());
    assert_eq!(r.read(1), None);

    let mut r = BitReader::new(&[]);
    assert_eq!(r.read_run(true), None);
}

#[test]
fn matches_a_bit_at_a_time_reference() {
    let mut state = 0x9E37_79B9u32;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };

    for len in [0usize, 1, 7, 8, 9, 15, 33, 100] {
        for _ in 0..50 {
            // Bias towards long runs so `read_run` is exercised.
            let data: Vec<u8> = core::iter::repeat_with(|| match next() % 4 {
                0 => 0x00,
                1 => 0xFF,
                _ => next().to_le_bytes()[0],
            })
            .take(len)
            .collect();

            let mut fast = BitReader::new(&data);
            let mut naive = NaiveReader { data: &data, pos: 0 };

            for _ in 0..(len * 8 + 4) {
                match next() % 5 {
                    0 => {
                        let n = next() % 33;
                        assert_eq!(fast.read(n), naive.read(n), "read({n}) on {data:02x?}");
                    }
                    1 => assert_eq!(fast.read_run(false), naive.read_run(false), "zeros on {data:02x?}"),
                    2 => assert_eq!(fast.read_run(true), naive.read_run(true), "ones on {data:02x?}"),
                    3 => {
                        let n = next() % 33;
                        assert_eq!(
                            fast.read_padded(n),
                            naive.read_padded(n),
                            "read_padded({n}) on {data:02x?}"
                        );
                    }
                    _ => {
                        let limit = next() % 150;
                        assert_eq!(
                            fast.read_zero_run(limit),
                            naive.read_zero_run(limit),
                            "read_zero_run({limit}) on {data:02x?}"
                        );
                    }
                }
                assert_eq!(fast.is_empty(), naive.remaining() == 0, "is_empty on {data:02x?}");
            }
        }
    }
}
