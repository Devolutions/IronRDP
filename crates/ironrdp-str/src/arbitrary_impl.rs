use arbitrary::{Arbitrary, Error, Result, Unstructured};

use crate::fixed::FixedString;
use crate::multi_sz::MultiSzString;
use crate::prefixed::{LengthPrefix, NullTerminatorPolicy, PrefixedString};
use crate::unframed::UnframedString;

// Generate code units directly so fuzzers also reach unpaired surrogates.
impl<'a> Arbitrary<'a> for UnframedString {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self::from_wire_units(u.arbitrary()?))
    }
}

impl<'a, const N: usize> Arbitrary<'a> for FixedString<N> {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        units.truncate(N.saturating_sub(1));
        Self::from_wire_units(units).map_err(|_| Error::IncorrectFormat)
    }
}

impl<'a, P: LengthPrefix, N: NullTerminatorPolicy> Arbitrary<'a> for PrefixedString<P, N> {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        let max = if P::WIRE_SIZE == 2 {
            usize::from(u16::MAX)
        } else {
            usize::try_from(u32::MAX).unwrap_or(usize::MAX)
        };
        let capacity = if P::IS_BYTE_COUNT { max / 2 } else { max };
        units.truncate(capacity - usize::from(N::NULL_COUNTED_IN_PREFIX));
        Ok(Self::from_wire_units(units))
    }
}

impl<'a> Arbitrary<'a> for MultiSzString {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        if !units.is_empty() {
            units.push(0); // Last segment terminator
        }
        units.push(0); // List sentinel
        Self::from_wire_units_flat(units).map_err(|_| Error::IncorrectFormat)
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_core::{DecodeOwned, ReadCursor, encode_vec};

    use super::*;
    use crate::prefixed::{CbStringNullIncluded, CbU32StringNullIncluded};

    fn check<'a, T: Arbitrary<'a> + ironrdp_core::Encode + DecodeOwned + Eq + core::fmt::Debug>(bytes: &'a [u8]) {
        let value = T::arbitrary(&mut Unstructured::new(bytes)).unwrap();
        let wire = encode_vec(&value).unwrap();
        assert_eq!(T::decode_owned(&mut ReadCursor::new(&wire)).unwrap(), value);
    }

    // oracle: property a u16 byte count must fit the content and its two-byte terminator.
    #[test]
    fn generated_byte_count_fits_short_prefix() {
        let bytes = [1, 65, 0].repeat(32_768);
        check::<CbStringNullIncluded>(&bytes);
    }

    // oracle: property generated strings preserve unpaired surrogates across a wire round trip.
    #[test]
    fn generated_strings_round_trip() {
        // Each leading 1 requests another u16, starting with a lone high surrogate.
        let bytes = [1, 0, 0xd8, 1, 0, 0, 1, 65, 0, 0];
        check::<FixedString<2>>(&bytes);
        check::<MultiSzString>(&bytes);
        check::<CbStringNullIncluded>(&bytes);
        let value = CbU32StringNullIncluded::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
        assert!(value.to_native().is_err());
        let value = UnframedString::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
        assert!(value.to_native().is_err());
    }
}
