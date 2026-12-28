use crate::progressive::COEFFICIENTS_PER_COMPONENT;

const WORDS: usize = COEFFICIENTS_PER_COMPONENT / 64;

/// A set of coefficient positions of one 64x64 tile component, one bit for each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct CoefficientSet([u64; WORDS]);

impl CoefficientSet {
    pub(crate) const EMPTY: Self = Self([0; WORDS]);
    pub(crate) const ALL: Self = Self([u64::MAX; WORDS]);

    #[inline]
    pub(crate) fn insert(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    /// Adds `index` if `condition` holds, without branching on it.
    #[inline]
    pub(crate) fn insert_if(&mut self, index: usize, condition: bool) {
        self.0[index / 64] |= u64::from(condition) << (index % 64);
    }

    /// Adds the positions within `64 * word..64 * (word + 1)` whose bits are set in `bits`.
    #[inline]
    pub(crate) fn insert_word(&mut self, word: usize, bits: u64) {
        self.0[word] |= bits;
    }

    #[inline]
    pub(crate) fn contains(&self, index: usize) -> bool {
        (self.0[index / 64] >> (index % 64)) & 1 != 0
    }

    /// Adds the positions of `other`.
    pub(crate) fn extend(&mut self, other: &Self) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word |= other;
        }
    }

    /// The positions within `64 * word..64 * (word + 1)`, the lowest one in the lowest bit.
    #[inline]
    pub(crate) fn word(&self, word: usize) -> u64 {
        self.0[word]
    }
}

/// Splits `start..end` into the words of a [`CoefficientSet`], each with the mask of the bits inside the range.
#[inline]
pub(crate) fn words(start: usize, end: usize) -> impl Iterator<Item = (usize, u64)> {
    (start / 64..end.div_ceil(64)).map(move |word| {
        let first = start.saturating_sub(word * 64);
        let past_last = ((word + 1) * 64).saturating_sub(end);
        (word, (u64::MAX << first) & (u64::MAX >> past_last))
    })
}

/// The positions of the bits of `bits`, in ascending order.
#[inline]
pub(crate) fn set_bits(mut bits: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        #[expect(clippy::as_conversions, reason = "at most 64")]
        let bit = bits.trailing_zeros() as usize;
        (bits != 0).then(|| {
            bits &= bits - 1;
            bit
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_splits_into_the_words_that_hold_it() {
        for (start, end) in [(0, 1), (0, 64), (0, 65), (63, 64), (63, 65), (1023, 2046), (4015, 4096)] {
            let positions: Vec<usize> = words(start, end)
                .flat_map(|(word, mask)| set_bits(mask).map(move |bit| word * 64 + bit))
                .collect();
            assert_eq!(positions, (start..end).collect::<Vec<_>>());
        }
    }
}
