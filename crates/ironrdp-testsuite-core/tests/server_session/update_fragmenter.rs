//! Splitting a server update into Fast-Path Update PDUs ([MS-RDPBCGR] 2.2.9.1.2.1).
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_server_session::{MAX_FASTPATH_UPDATE_SIZE, UpdateFragmenter};

/// The fragmentation and data size of each PDU `fragmenter` encodes.
fn fragments(mut fragmenter: UpdateFragmenter) -> Vec<(Fragmentation, usize)> {
    let mut buffer = vec![0; fragmenter.size_hint()];
    let mut fragments = Vec::new();
    while let Some(written) = fragmenter.next(&mut buffer) {
        let mut cursor = ReadCursor::new(&buffer[..written]);
        decode_cursor::<FastPathHeader>(&mut cursor).expect("a Fast-Path header");
        let update = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor).expect("a Fast-Path update");
        assert!(cursor.is_empty(), "the fragmenter wrote exactly one PDU");
        fragments.push((update.fragmentation, update.data.len()));
    }
    fragments
}

// oracle: spec MS-RDPBCGR §2.2.9.1.2.1 sends data that fits one PDU as FASTPATH_FRAGMENT_SINGLE.
#[test]
fn small_data_is_a_single_fragment() {
    assert_eq!(
        fragments(UpdateFragmenter::new(UpdateCode::Bitmap, vec![1, 2, 3, 4])),
        [(Fragmentation::Single, 4)]
    );
}

// oracle: spec MS-RDPBCGR §2.2.9.1.2.1 splits larger data into FIRST, NEXT and LAST fragments.
#[test]
fn large_data_is_split_into_first_next_and_last_fragments() {
    let data = vec![0; MAX_FASTPATH_UPDATE_SIZE * 2 + 10];

    assert_eq!(
        fragments(UpdateFragmenter::new(UpdateCode::Bitmap, data)),
        [
            (Fragmentation::First, MAX_FASTPATH_UPDATE_SIZE),
            (Fragmentation::Next, MAX_FASTPATH_UPDATE_SIZE),
            (Fragmentation::Last, 10),
        ]
    );
}
