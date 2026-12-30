/// MSB-first bit-writer into a buffer that may turn out too small.
///
/// RLGR does not guarantee compression, and callers size the buffer on an assumed ratio rather than a bound.
/// A high-entropy tile paired with a light quantization table can need more than they reserved.
/// What does not fit is dropped but still counted, so that [`Self::finish`] tells how many bytes were needed.
#[cfg_attr(feature = "__test", visibility::make(pub))]
pub(crate) struct BitWriter<'a> {
    /// Bytes not yet written.
    rest: &'a mut [u8],
    /// Buffered bits, the next one to be written highest.
    ///
    /// INVARIANT: The buffered bits are the `len` lowest; the bits above them are stale.
    acc: u64,
    /// Number of valid bits in `acc`.
    ///
    /// INVARIANT: `len < 32` between calls.
    len: u32,
    /// Number of bits asked for so far.
    total: usize,
}

impl<'a> BitWriter<'a> {
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn new(output: &'a mut [u8]) -> Self {
        Self {
            rest: output,
            acc: 0,
            len: 0,
            total: 0,
        }
    }

    /// Writes the `n` lowest bits of `val` (`n <= 32`).
    /// The bits above them must be zero.
    #[inline]
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "u32-to-usize conversion and the 32 lowest bits, hot loop"
    )]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn write(&mut self, n: u32, val: u32) {
        debug_assert!(n <= 32 && u64::from(val) >> n == 0);
        self.acc = (self.acc << n) | u64::from(val);
        self.len += n;
        self.total += n as usize;
        if 32 <= self.len {
            self.len -= 32;
            self.push(&((self.acc >> self.len) as u32).to_be_bytes());
        }
    }

    /// Writes `n` ones.
    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn write_ones(&mut self, mut n: u32) {
        if 32 <= n {
            n = self.fill_ones(n);
        }
        self.write(n, (1 << n) - 1);
    }

    /// Writes as many of `n` ones as whole bytes take, and returns how many are left (`8 <= n`).
    #[expect(clippy::as_conversions, reason = "u32-to-usize conversion")]
    fn fill_ones(&mut self, n: u32) -> u32 {
        // The number of ones that bring the buffered bits to a byte boundary.
        let up_to_a_byte = self.len.wrapping_neg() % 8;
        self.write(up_to_a_byte, (1 << up_to_a_byte) - 1);
        self.flush();

        let n = n - up_to_a_byte;
        let bytes = n as usize / 8;
        let fitting = bytes.min(self.rest.len());
        let (now, later) = core::mem::take(&mut self.rest).split_at_mut(fitting);
        now.fill(0xFF);
        self.rest = later;
        self.total += bytes * 8;
        n % 8
    }

    /// Writes what is still buffered, with zeros after the last bit, and returns the number of bytes needed for all bits.
    /// The output is cut off if that is more than the buffer has room for.
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn finish(mut self) -> usize {
        self.flush();
        self.total.div_ceil(8)
    }

    /// Writes the buffered bits, with zeros up to the next byte boundary.
    #[inline]
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "u32-to-usize conversion and the 32 lowest bits"
    )]
    fn flush(&mut self) {
        let buffered = ((self.acc << (32 - self.len)) as u32).to_be_bytes();
        self.push(&buffered[..self.len.div_ceil(8) as usize]);
        self.len = 0;
    }

    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(self.rest.len());
        let (now, later) = core::mem::take(&mut self.rest).split_at_mut(n);
        now.copy_from_slice(&bytes[..n]);
        self.rest = later;
    }
}
