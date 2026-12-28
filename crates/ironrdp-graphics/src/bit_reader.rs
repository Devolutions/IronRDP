/// MSB-first bit-reader.
#[cfg_attr(feature = "__test", visibility::make(pub))]
pub(crate) struct BitReader<'a> {
    /// Bytes not yet loaded into `acc`.
    data: &'a [u8],
    /// Buffered bits. The next bit to be read is bit 63.
    ///
    /// INVARIANT: The bits below the `len` valid ones are the first bits of `data` or zeros, and zeros once `data` is
    /// empty.
    acc: u64,
    /// Number of valid bits in `acc`.
    ///
    /// INVARIANT: `len < 64`, so shifting `acc` by it never overflows.
    len: u32,
}

impl<'a> BitReader<'a> {
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut this = Self { data, acc: 0, len: 0 };
        this.refill();
        this
    }

    /// Tops `acc` up to more than 32 bits when input remains, so any read of up
    /// to 32 bits is served without a second bounds check.
    #[inline]
    fn refill(&mut self) {
        if 32 < self.len {
            return;
        }

        if let Some(&next) = self.data.first_chunk::<8>() {
            self.acc |= u64::from_be_bytes(next) >> self.len;
            // Only whole bytes leave `data`.
            // The bits of the next one that `acc` received too are set again, to the same values, by the next refill.
            let bytes = (63 - self.len) / 8;
            #[expect(clippy::as_conversions, reason = "at most 7")]
            let consumed = bytes as usize;
            self.data = &self.data[consumed..];
            self.len += bytes * 8;
            return;
        }

        while self.len < 56 {
            let Some((&byte, rest)) = self.data.split_first() else {
                break;
            };
            self.data = rest;
            self.acc |= u64::from(byte) << (56 - self.len);
            self.len += 8;
        }
    }

    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0 && self.data.is_empty()
    }

    /// Consumes `n` buffered bits. `n` must not exceed `self.len`.
    #[inline]
    fn consume(&mut self, n: u32) {
        debug_assert!(n <= self.len);
        self.acc <<= n;
        self.len -= n;
    }

    /// Reads `n` bits (`n <= 32`) MSB-first, or returns `None` without consuming
    /// anything if fewer than `n` bits remain.
    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn read(&mut self, n: u32) -> Option<u32> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Some(0);
        }
        self.refill();
        if self.len < n {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::as_conversions,
            reason = "n <= 32, so the shift leaves 32 bits"
        )]
        let value = (self.acc >> (64 - n)) as u32;
        self.consume(n);
        Some(value)
    }

    /// Reads `n` bits (`n <= 32`) MSB-first, taking zeros for the bits past the end.
    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn read_padded(&mut self, n: u32) -> u32 {
        debug_assert!(n <= 32);
        self.refill();
        // The bits below the valid ones are zeros when fewer than `n` remain, because `data` is empty then.
        #[expect(clippy::as_conversions, reason = "the shifts leave 32 bits")]
        let value = (self.acc >> 32 >> (32 - n)) as u32;
        self.consume(n.min(self.len));
        value
    }

    /// Reads a run of zeros that ends with a one or after `limit` zeros, and returns its length.
    ///
    /// The one is consumed too.
    /// The bits past the end are zeros.
    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn read_zero_run(&mut self, limit: u32) -> u32 {
        let mut total = 0;

        loop {
            self.refill();
            if self.len == 0 {
                return limit;
            }

            let run = self.acc.leading_zeros().min(self.len);
            if limit - total <= run {
                self.consume(limit - total);
                return limit;
            }

            total += run;
            self.consume(run);
            if self.len != 0 {
                self.consume(1);
                return total;
            }
        }
    }

    /// Reads a run of bits equal to `value` and the opposite bit that ends it, and returns the length of the run.
    ///
    /// Returns `None`, with nothing left to read, if the input ends before the run does.
    #[inline]
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    pub(crate) fn read_run(&mut self, value: bool) -> Option<usize> {
        let mut total = 0;

        loop {
            self.refill();

            // Count leading zeros either way by inverting for a run of ones.
            let word = if value { !self.acc } else { self.acc };
            let run = word.leading_zeros();
            if run < self.len {
                self.consume(run + 1);
                #[expect(clippy::as_conversions, reason = "less than 64")]
                return Some(total + run as usize);
            }
            if self.len == 0 {
                return None;
            }

            // The whole buffer matched. Drop it and look at the next one.
            #[expect(clippy::as_conversions, reason = "less than 64")]
            let matched = self.len as usize;
            total += matched;
            self.consume(self.len);
        }
    }
}
