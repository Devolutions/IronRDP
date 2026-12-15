//! Framing of the pipe between a client and Windows App's `RdpTwainProxy.exe` ([`PROTOCOL.md`]).
//!
//! Pipe messages are data-plane frames. A client attaches with operation `0x1C` carrying its process ID and receives
//! operation `0x1D` carrying a proxy instance cookie and an attachment ID. It then forwards each server request with a
//! 12-byte trailer of `"TWN1"`, the cookie and the attachment ID, counted in `frameLength`, and relays the proxy's answer
//! unchanged.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#proxy-pipe

use ironrdp_rdptwain::twain::FRAME_HEADER_SIZE;

/// Operation of the attach request.
pub const ATTACH_REQUEST: u16 = 0x1C;
/// Operation of the attach response.
pub const ATTACH_RESPONSE: u16 = 0x1D;
/// Magic that starts the attachment trailer.
pub const TRAILER_MAGIC: [u8; 4] = *b"TWN1";
/// Size of the attachment trailer.
pub const TRAILER_SIZE: usize = 4 /* Magic */ + 4 /* Cookie */ + 4 /* AttachmentId */;

/// Proxy attachment that a forwarded request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attachment {
    pub cookie: u32,
    pub attachment_id: u32,
}

/// Encodes the attach request for the client process `process_id`.
pub fn attach_request(process_id: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_SIZE + 4);
    frame.extend_from_slice(&ATTACH_REQUEST.to_le_bytes());
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(
        &u32::try_from(FRAME_HEADER_SIZE + 4 /* ProcessId */)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    frame.extend_from_slice(&process_id.to_le_bytes());
    frame
}

/// Decodes an attach response, or returns `None` when the frame is not one.
pub fn parse_attach_response(frame: &[u8]) -> Option<Attachment> {
    let u32_at = |offset: usize| {
        frame
            .get(offset..offset + 4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let operation = u16::from_le_bytes([*frame.first()?, *frame.get(1)?]);
    let frame_length = usize::try_from(u32_at(4)?).ok()?;
    if operation != ATTACH_RESPONSE || frame_length != frame.len() {
        return None;
    }
    Some(Attachment {
        cookie: u32_at(FRAME_HEADER_SIZE)?,
        attachment_id: u32_at(FRAME_HEADER_SIZE + 4)?,
    })
}

/// Appends the attachment trailer to a request frame and counts it in `frameLength`.
///
/// Returns `None` when `frame` has no frame header or grows past the 32-bit length.
pub fn with_trailer(frame: &[u8], attachment: Attachment) -> Option<Vec<u8>> {
    let header = frame.get(..FRAME_HEADER_SIZE)?;
    let frame_length = u32::try_from(frame.len() + TRAILER_SIZE).ok()?;
    let mut forwarded = Vec::with_capacity(frame.len() + TRAILER_SIZE);
    forwarded.extend_from_slice(&header[..4]);
    forwarded.extend_from_slice(&frame_length.to_le_bytes());
    forwarded.extend_from_slice(&frame[FRAME_HEADER_SIZE..]);
    forwarded.extend_from_slice(&TRAILER_MAGIC);
    forwarded.extend_from_slice(&attachment.cookie.to_le_bytes());
    forwarded.extend_from_slice(&attachment.attachment_id.to_le_bytes());
    Some(forwarded)
}
