//! MSB-first reader for a compressed segment. A token prefix is at most nine
//! bits, so two adjacent bytes always suffice, even at the last bit of a byte.
use super::ZgfxError;

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8], bit_count: usize) -> Self {
        debug_assert!(bit_count <= bytes.len() * 8);
        Self {
            bytes,
            position: 0,
            end: bit_count,
        }
    }

    pub(super) fn remaining(&self) -> usize {
        self.end - self.position
    }

    /// Inspect the next nine bits. The caller checks the actual length of the
    /// selected token before consuming it. Trailing bits cannot change a
    /// shorter prefix, as all suffixes map to the same token.
    pub(super) fn peek(&self) -> usize {
        debug_assert!(self.remaining() > 0);
        let byte = self.position / 8;
        let word = u16::from_be_bytes([self.bytes[byte], self.bytes.get(byte + 1).copied().unwrap_or(0)]);
        usize::from((word << (self.position % 8)) >> 7)
    }

    pub(super) fn skip(&mut self, count: usize) -> Result<(), ZgfxError> {
        if count > self.remaining() {
            return Err(ZgfxError::IncompleteBitStream {
                needed: count,
                remaining: self.remaining(),
            });
        }
        self.position += count;
        Ok(())
    }

    pub(super) fn read(&mut self, mut count: usize) -> Result<usize, ZgfxError> {
        if count > self.remaining() {
            return Err(ZgfxError::IncompleteBitStream {
                needed: count,
                remaining: self.remaining(),
            });
        }
        let mut value = 0;
        while count > 0 {
            let take = count.min(9);
            value = (value << take) | (self.peek() >> (9 - take));
            self.position += take;
            count -= take;
        }
        Ok(value)
    }

    /// Count and consume the unary match-length prefix through its zero bit.
    pub(super) fn match_prefix(&mut self) -> Result<usize, ZgfxError> {
        let start = self.remaining();
        while self.remaining() > 0 {
            let word = u16::try_from(self.peek()).expect("peek returns nine bits") << 7;
            let ones = usize::try_from(word.leading_ones()).expect("at most nine ones");
            self.position += ones.min(self.remaining());
            if ones < 9 && self.remaining() > 0 {
                let count = start - self.remaining();
                self.position += 1;
                return Ok(count);
            }
        }
        Err(ZgfxError::IncompleteBitStream {
            needed: start + 1,
            remaining: start,
        })
    }

    /// Unencoded runs are byte-aligned, so no bit copy or temporary allocation is needed.
    pub(super) fn unencoded(&mut self, length: usize) -> Result<&'a [u8], ZgfxError> {
        self.skip((8 - self.position % 8) % 8)?;
        let start = self.position / 8;
        // The run length is a 15-bit count of bytes.
        self.skip(
            length
                .checked_mul(8)
                .ok_or(ZgfxError::InvalidIntegralConversion("unencoded byte-run bit count"))?,
        )?;
        Ok(&self.bytes[start..start + length])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitvec::field::BitField as _;
    use bitvec::prelude::{BitSlice, Msb0};

    // oracle: MSB-first fields read with bitvec, the previous implementation.
    #[test]
    fn fields_and_unary_lengths_match_at_every_alignment() {
        let data = [0xce, 0xfb, 0xff, 0xff, 0xaf, 0xd1, 0x80, 0x42, 0xff, 0];
        let bits = BitSlice::<u8, Msb0>::from_slice(&data);
        for start in 0..bits.len() {
            for count in 1..=(bits.len() - start).min(usize::BITS.try_into().unwrap()) {
                let mut reader = Reader::new(&data, start + count);
                reader.skip(start).unwrap();
                assert_eq!(
                    reader.read(count).unwrap(),
                    bits[start..start + count].load_be::<usize>()
                );
                assert_eq!(reader.remaining(), 0);
                assert!(reader.read(1).is_err());
            }
            let mut reader = Reader::new(&data, bits.len());
            reader.skip(start).unwrap();
            let ones = bits[start..].leading_ones();
            assert_eq!(reader.match_prefix().unwrap(), ones);
            assert_eq!(reader.remaining(), bits.len() - start - ones - 1);
        }
    }
}
