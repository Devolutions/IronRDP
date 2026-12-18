use arbitrary::Arbitrary;

use crate::encoded::{EncodedString, Encoding, SecretString};
use crate::fixed::FixedString;
use crate::multi_sz::MultiSzString;
use crate::prefixed::{LengthPrefix, NullTerminatorPolicy, PrefixedString};
use crate::unframed::UnframedString;

// Generate code units directly so fuzzers also reach unpaired surrogates.
impl<'a> Arbitrary<'a> for UnframedString {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self::from_wire_units(u.arbitrary()?))
    }
}

impl<'a, const N: usize> Arbitrary<'a> for FixedString<N> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        // INVARIANT: A nonempty fixed field reserves one code unit for the terminator.
        units.truncate(N.saturating_sub(1));
        // A zero-width field cannot hold even the terminator.
        Self::from_wire_units(units).map_err(|_| arbitrary::Error::IncorrectFormat)
    }
}

impl<'a, P: LengthPrefix, N: NullTerminatorPolicy> Arbitrary<'a> for PrefixedString<P, N> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        let max = if P::WIRE_SIZE == 2 {
            usize::from(u16::MAX)
        } else {
            usize::try_from(u32::MAX).unwrap_or(usize::MAX)
        };
        let capacity = if P::IS_BYTE_COUNT { max / 2 } else { max };
        // INVARIANT: The prefix must fit the content and any counted terminator.
        units.truncate(capacity - usize::from(N::NULL_COUNTED_IN_PREFIX));
        Ok(Self::from_wire_units(units))
    }
}

impl<'a> Arbitrary<'a> for MultiSzString {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut units = u.arbitrary::<Vec<u16>>()?;
        if !units.is_empty() {
            units.push(0); // Last segment terminator.
        }
        units.push(0); // List sentinel.
        // Keep the constructor authoritative if segment validation changes.
        Self::from_wire_units_flat(units).map_err(|_| arbitrary::Error::IncorrectFormat)
    }
}

impl<'a> Arbitrary<'a> for Encoding {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(if u.arbitrary()? {
            Self::Unicode
        } else {
            Self::Ansi(u.arbitrary()?)
        })
    }
}

impl<'a> Arbitrary<'a> for EncodedString {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self::from_wire(u.arbitrary()?, u.arbitrary()?))
    }
}

impl<'a> Arbitrary<'a> for SecretString {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self::from_wire(u.arbitrary()?, u.arbitrary()?))
    }
}
