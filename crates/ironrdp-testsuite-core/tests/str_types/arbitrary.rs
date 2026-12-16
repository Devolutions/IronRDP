use arbitrary::{Arbitrary, Unstructured};
use ironrdp_core::{DecodeOwned, ReadCursor, WriteCursor, encode_vec};
use ironrdp_str::fixed::FixedString;
use ironrdp_str::multi_sz::MultiSzString;
use ironrdp_str::prefixed::{
    CbStringNullExcluded, CbStringNullIncluded, CbU32StringNullIncluded, Cch32String, CchString, RailString,
};
use ironrdp_str::unframed::UnframedString;
use proptest::prelude::proptest;

fn check<'a, T: Arbitrary<'a> + ironrdp_core::Encode + DecodeOwned + Eq + core::fmt::Debug>(bytes: &'a [u8]) {
    let value = T::arbitrary(&mut Unstructured::new(bytes)).unwrap();
    let wire = encode_vec(&value).unwrap();
    assert_eq!(
        T::decode_owned(&mut ReadCursor::new(&wire)).unwrap(),
        value,
        "{}",
        core::any::type_name::<T>()
    );
}

// oracle: property round-trip
#[test]
fn generated_strings_fit_short_prefixes() {
    // Feed both byte and code-unit prefixes more than a u16 can represent.
    let bytes = [1, 65, 0].repeat(65_536);
    let units = Vec::<u16>::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
    assert!(units.len() > usize::from(u16::MAX));
    check::<CbStringNullIncluded>(&bytes);
    check::<CbStringNullExcluded>(&bytes);
    check::<CchString>(&bytes);
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn generated_strings_round_trip(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..256)) {
        check::<FixedString<2>>(&bytes);
        check::<MultiSzString>(&bytes);
        check::<CbStringNullIncluded>(&bytes);
        check::<CchString>(&bytes);
        check::<CbStringNullExcluded>(&bytes);
        check::<RailString>(&bytes);
        check::<Cch32String>(&bytes);
        check::<CbU32StringNullIncluded>(&bytes);

        let value = UnframedString::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
        let mut wire = vec![0; value.wire_size()];
        value.encode_into(&mut WriteCursor::new(&mut wire)).unwrap();
        let decoded = UnframedString::decode_from_byte_len(&mut ReadCursor::new(&wire), wire.len()).unwrap();
        proptest::prop_assert_eq!(decoded, value);
    }
}
