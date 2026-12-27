use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use std::alloc::System;

use ironrdp_pdu::utils::{CharacterSet, decode_string};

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
// oracle: mutant decoding through a second buffer, growing the output while filling it, or copying it again to drop the null padding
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

    assert_eq!(decoded, text);
    assert_eq!(allocations, 1);
}
