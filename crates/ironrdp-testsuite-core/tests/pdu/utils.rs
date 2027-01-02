use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use std::alloc::System;

use ironrdp_core::ReadCursor;
use ironrdp_pdu::utils::{CharacterSet, decode_string, read_string_from_cursor};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

/// The system allocator, counting the allocations of each thread, so that tests running in parallel do not count each
/// other's.
///
/// `realloc` and `alloc_zeroed` keep their default bodies, which call `alloc`.
struct CountingAllocator;

// SAFETY: Both methods forward to `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        // SAFETY: The caller keeps the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The caller keeps the contract of `dealloc`, and `System` allocated `ptr`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The string may be a password, and the caller can only wipe the buffer it gets back.
#[rstest::rstest]
fn a_decoded_string_is_the_only_allocation(
    #[values(CharacterSet::Ansi, CharacterSet::Unicode)] character_set: CharacterSet,
    #[values("\0", "\0\0\0")] padding: &str,
) {
    // One to four bytes per character in UTF-8, and a surrogate pair in UTF-16.
    let text = "p\u{e4}ssword \u{5bc6}\u{1f511}";
    let padded = format!("{text}{padding}");
    let encoded = match character_set {
        CharacterSet::Ansi => padded.into_bytes(),
        CharacterSet::Unicode => padded.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    };

    let before = ALLOCATIONS.get();
    let decoded = decode_string(&encoded, character_set, false).unwrap();
    let allocations = ALLOCATIONS.get() - before;

    // oracle: reference Devolutions/IronRDP@10222b64064bcb46bfbb3357a1b23e01885a151a:crates/ironrdp-pdu/src/utils.rs
    assert_eq!(decoded, text);
    // oracle: mutant decoding through a second buffer, growing the output while filling it, or copying it again to drop the null padding
    assert_eq!(allocations, 1);
}

/// `None` stands for a decoding error. `consumed` is where the cursor ends up in either case.
// oracle: reference Devolutions/IronRDP@10222b64064bcb46bfbb3357a1b23e01885a151a:crates/ironrdp-pdu/src/utils.rs
#[rstest::rstest]
#[case::utf16_up_to_the_terminator(CharacterSet::Unicode, true, b"a\0\0\0b\0", Some("a"), 4)]
#[case::utf16_without_a_terminator(CharacterSet::Unicode, true, b"a\0b\0", Some("ab"), 4)]
#[case::utf16_null_inside(CharacterSet::Unicode, false, b"a\0\0\0b\0\0\0", Some("a\0b"), 8)]
#[case::utf16_nulls_only(CharacterSet::Unicode, false, b"\0\0\0\0", Some(""), 4)]
#[case::utf16_odd_last_byte(CharacterSet::Unicode, false, b"a\0b", Some("a"), 2)]
#[case::utf16_lone_high_surrogate(CharacterSet::Unicode, false, b"a\0\x3d\xd8\0\0", None, 6)]
#[case::utf16_lone_low_surrogate(CharacterSet::Unicode, false, b"\x11\xdda\0", None, 4)]
#[case::ansi_up_to_the_terminator(CharacterSet::Ansi, true, b"a\0b", Some("a"), 2)]
#[case::ansi_null_inside(CharacterSet::Ansi, false, b"a\0b\0\0", Some("a\0b"), 5)]
#[case::ansi_nulls_only(CharacterSet::Ansi, false, b"\0\0", Some(""), 2)]
#[case::ansi_invalid_utf8(CharacterSet::Ansi, false, b"a\xff\0", None, 3)]
fn a_string_is_decoded_up_to_its_padding(
    #[case] character_set: CharacterSet,
    #[case] read_null_terminator: bool,
    #[case] encoded: &[u8],
    #[case] expected: Option<&str>,
    #[case] consumed: usize,
) {
    let mut cursor = ReadCursor::new(encoded);

    let decoded = read_string_from_cursor(&mut cursor, character_set, read_null_terminator);

    assert_eq!(decoded.ok().as_deref(), expected);
    assert_eq!(cursor.pos(), consumed);
}
