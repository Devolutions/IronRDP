use arbitrary::{Arbitrary, Unstructured};
use ironrdp_core::{DecodeOwned, ReadCursor, encode_vec};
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
    // Each triple requests one more U+0041, enough to overflow both short prefix kinds.
    let bytes = [1, 65, 0].repeat(65_536);
    assert_eq!(
        Vec::<u16>::arbitrary(&mut Unstructured::new(&bytes)).unwrap().len(),
        65_536
    );
    check::<CbStringNullIncluded>(&bytes);
    check::<CbStringNullExcluded>(&bytes);
    check::<RailString>(&bytes);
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
    }
}

// oracle: spec Unicode Standard §3.9, D91
#[test]
fn generators_reach_unpaired_surrogates() {
    // Each leading 1 requests another u16, starting with a lone high surrogate.
    let bytes = [1, 0, 0xd8, 1, 0, 0, 1, 65, 0, 0];
    let prefixed = CbU32StringNullIncluded::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
    assert!(prefixed.to_native().is_err());
    let unframed = UnframedString::arbitrary(&mut Unstructured::new(&bytes)).unwrap();
    assert!(unframed.to_native().is_err());
}
