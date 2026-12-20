use std::borrow::Cow;
use std::sync::{Arc, Mutex, MutexGuard};

use ironrdp_core::{ReadCursor, decode_cursor, encode_vec};
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader};
use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::rdp::headers::{BASIC_SECURITY_HEADER_SIZE, BasicSecurityHeader, BasicSecurityHeaderFlags as Flags};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{Action, mcs};

use crate::{RdpSecurity, SecurityError, SharedSecurity};

const MAC_SIZE: usize = 8;
// A two-byte PER length reserves its high bit for the length discriminator.
const MAX_PER_LENGTH: usize = 0x7fff;
const MAX_FAST_PATH_DATA: usize = MAX_PER_LENGTH - 3 /* long header */ - MAC_SIZE;

impl SharedSecurity {
    /// Derives the client streams using [MS-RDPBCGR] section 5.3.5, "Initial Session Key Generation".
    /// Rejects unsupported combinations of server-selected encryption level and method.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn new(
        client_random: &[u8; 32],
        server_random: &[u8; 32],
        method: EncryptionMethod,
        level: EncryptionLevel,
    ) -> Result<Self, SecurityError> {
        let security = RdpSecurity::new(client_random, server_random, method, level)?;
        Ok(Self(Arc::new(Mutex::new(security))))
    }

    pub(super) fn lock(&self) -> Result<MutexGuard<'_, RdpSecurity>, SecurityError> {
        let state = self.0.lock().map_err(|_| SecurityError::InvalidState)?;
        if state.failed {
            return Err(SecurityError::InvalidState);
        }
        Ok(state)
    }

    /// Protects Confirm Active before switching subsequent sends to the negotiated checksum mode.
    /// See [MS-RDPBCGR] section 5.3.6.1.1, "Salted MAC Generation".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encrypt_confirm_active(
        &self,
        frame: &[u8],
        io_channel_id: u16,
        salted_checksum: bool,
    ) -> Result<Vec<u8>, SecurityError> {
        let mut src = ReadCursor::new(frame);
        let X224(req) =
            decode_cursor::<X224<mcs::SendDataRequest<'_>>>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
        // The Share Control pduType combines version 1 with PDUTYPE_CONFIRMACTIVEPDU (3).
        if !src.is_empty() || req.channel_id != io_channel_id || req.user_data.get(2..4) != Some(&[0x13, 0]) {
            return Err(SecurityError::InvalidFrame);
        }
        let mut state = self.lock()?;
        let packet = encrypt_request(&mut state, &req, io_channel_id, None)?;
        state.secure_checksum = salted_checksum;
        Ok(packet)
    }

    /// Protects a Client Info, licensing or message-channel PDU whose basic header is already encoded.
    /// See [MS-RDPBCGR] section 2.2.8.1.1.2, "Security Headers".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encrypt_with_header(&self, data: &[u8]) -> Result<Vec<u8>, SecurityError> {
        let mut src = ReadCursor::new(data);
        let header = decode_cursor::<BasicSecurityHeader>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
        let mut state = self.lock()?;
        encrypt_payload(&mut state, header.flags, src.remaining())
    }

    /// Protects one fast-path input frame or a batch of complete X.224 Send Data Requests in wire order.
    /// A standalone MCS Disconnect Provider Ultimatum carries no security header.
    /// Pass only plaintext channel chunks: their length field can also look like encryption flags.
    /// A failed batch invalidates the stream if it already consumed a packet.
    /// See [MS-RDPBCGR] section 5.3.8, "Packet Layout in the I/O Data Stream".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn encrypt_frame(
        &self,
        frame: &[u8],
        io_channel_id: u16,
        message_channel_id: Option<u16>,
    ) -> Result<Vec<u8>, SecurityError> {
        let mut state = self.lock()?;
        let Some(&first) = frame.first() else {
            return Ok(Vec::new());
        };
        let mut src = ReadCursor::new(frame);
        if Action::from_fp_output_header(first).map_err(|_| SecurityError::InvalidFrame)? == Action::FastPath {
            // The optional extended event count follows the MAC, so it belongs to the encrypted body.
            // Decode only the common header and length, leaving that byte in the payload.
            let header = decode_cursor::<FastPathHeader>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
            if !header.flags.is_empty()
                || header.data_length != src.remaining().len()
                || MAX_FAST_PATH_DATA < header.data_length
            {
                return Err(SecurityError::InvalidFrame);
            }
            let mut flags = EncryptionFlags::ENCRYPTED;
            flags.set(EncryptionFlags::SECURE_CHECKSUM, state.secure_checksum);
            let mut out = encode_vec(&FastPathHeader::new(flags, MAC_SIZE + header.data_length))
                .map_err(|_| SecurityError::InvalidFrame)?;
            out[0] |= first & 0x3c; // numEvents
            sign_and_encrypt(&mut state, src.remaining(), &mut out);
            return Ok(out);
        }

        let before = state.outbound.total;
        let batch = encrypt_batch(&mut state, src, io_channel_id, message_channel_id);
        if batch.is_err() && state.outbound.total != before {
            // The caller cannot send a discarded prefix, and RC4 cannot roll it back.
            state.failed = true;
        }
        batch
    }

    /// Authenticates a received frame and removes its encryption envelope before dispatch.
    /// See [MS-RDPBCGR] section 5.3.6, "Encrypting and Decrypting the I/O Data Stream".
    /// Returns the reconstructed frame and the byte count for [3.2.5.14] Network Characteristics Detection.
    /// Count only data after the security header, or the entire frame when no header was present.
    /// Only pass the I/O channel as `license_channel_id` while expecting a licensing PDU.
    /// A MAC mismatch invalidates the connection, including all clones of this handle.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    /// [3.2.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/16ffa852-8aa7-481c-99a0-36c1a9a198f6
    pub fn decrypt_frame<'a>(
        &self,
        action: Action,
        frame: &'a [u8],
        message_channel_id: Option<u16>,
        license_channel_id: Option<u16>,
    ) -> Result<(Cow<'a, [u8]>, usize), SecurityError> {
        let mut state = self.lock()?;
        let mut src = ReadCursor::new(frame);
        if action == Action::FastPath {
            let header = decode_cursor::<FastPathHeader>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
            if header.data_length != src.remaining().len() {
                return Err(SecurityError::InvalidFrame);
            }
            if !header.flags.contains(EncryptionFlags::ENCRYPTED) {
                if state.level == EncryptionLevel::Low && header.flags.is_empty() {
                    return Ok((Cow::Borrowed(frame), frame.len()));
                }
                return Err(SecurityError::MissingEncryption);
            }
            let salted = header.flags.contains(EncryptionFlags::SECURE_CHECKSUM);
            let body = verify(&mut state, src.remaining(), salted)?;
            let mut out = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), body.len()))
                .map_err(|_| SecurityError::InvalidFrame)?;
            out.extend_from_slice(&body);
            return Ok((Cow::Owned(out), body.len()));
        }

        let pdu = decode_cursor::<X224<mcs::McsMessage<'_>>>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
        let mcs::McsMessage::SendDataIndication(data) = pdu.0 else {
            return Ok((Cow::Borrowed(frame), frame.len()));
        };
        let mut body = ReadCursor::new(&data.user_data);
        let header = decode_cursor::<BasicSecurityHeader>(&mut body).map_err(|_| SecurityError::InvalidFrame)?;
        let flags = header.flags;
        let message = Some(data.channel_id) == message_channel_id;
        let license = Some(data.channel_id) == license_channel_id && flags.contains(Flags::LICENSE_PKT);
        let keep_header = message || license || flags.contains(Flags::REDIRECTION_PKT);
        let mut plain = if flags.intersects(Flags::ENCRYPT | Flags::REDIRECTION_PKT) {
            verify(&mut state, body.remaining(), flags.contains(Flags::SECURE_CHECKSUM))?
        } else {
            // MS-RDPBCGR sections 2.2.14.3, 2.2.15.1 and 2.2.16.1 allow basic headers on these messages.
            let optional = license
                || (message && flags.intersects(Flags::AUTODETECT_REQ | Flags::TRANSPORT_REQ | Flags::HEARTBEAT));
            if flags.contains(Flags::SECURE_CHECKSUM) || (state.level != EncryptionLevel::Low && !optional) {
                return Err(SecurityError::MissingEncryption);
            }
            if keep_header {
                return Ok((Cow::Borrowed(frame), body.len()));
            }
            body.remaining().to_vec()
        };
        let payload_len = plain.len();
        if keep_header {
            let header = BasicSecurityHeader {
                flags: flags - (Flags::ENCRYPT | Flags::SECURE_CHECKSUM),
            };
            let mut framed = encode_vec(&header).map_err(|_| SecurityError::InvalidFrame)?;
            framed.append(&mut plain);
            plain = framed;
        }
        let indication = mcs::SendDataIndication {
            initiator_id: data.initiator_id,
            channel_id: data.channel_id,
            user_data: Cow::Owned(plain),
        };
        let out = encode_vec(&X224(indication)).map_err(|_| SecurityError::InvalidFrame)?;
        Ok((Cow::Owned(out), payload_len))
    }
}

fn encrypt_batch(
    state: &mut RdpSecurity,
    mut src: ReadCursor<'_>,
    io_channel_id: u16,
    message_channel_id: Option<u16>,
) -> Result<Vec<u8>, SecurityError> {
    let mut out = Vec::with_capacity(src.len());
    while !src.is_empty() {
        let pdu = decode_cursor::<X224<mcs::McsMessage<'_>>>(&mut src).map_err(|_| SecurityError::InvalidFrame)?;
        let req = match pdu.0 {
            mcs::McsMessage::SendDataRequest(req) => req,
            mcs::McsMessage::DisconnectProviderUltimatum(ultimatum) if out.is_empty() && src.is_empty() => {
                return encode_vec(&X224(ultimatum)).map_err(|_| SecurityError::InvalidFrame);
            }
            _ => return Err(SecurityError::InvalidFrame),
        };
        out.extend_from_slice(&encrypt_request(state, &req, io_channel_id, message_channel_id)?);
    }
    Ok(out)
}

fn encrypt_request(
    state: &mut RdpSecurity,
    req: &mcs::SendDataRequest<'_>,
    io_channel_id: u16,
    message_channel_id: Option<u16>,
) -> Result<Vec<u8>, SecurityError> {
    let mut body = ReadCursor::new(&req.user_data);
    let flags = if Some(req.channel_id) == message_channel_id {
        decode_cursor::<BasicSecurityHeader>(&mut body)
            .map_err(|_| SecurityError::InvalidFrame)?
            .flags
    } else {
        // On the I/O channel a nonzero Share Control pduType occupies the same bytes as our zero flagsHi.
        // Static channels have a message length there instead, so this test would reject valid chunks.
        if req.channel_id == io_channel_id && matches!(req.user_data.get(2..4), None | Some([0, 0])) {
            return Err(SecurityError::InvalidFrame);
        }
        Flags::empty()
    };
    let secured = mcs::SendDataRequest {
        initiator_id: req.initiator_id,
        channel_id: req.channel_id,
        user_data: Cow::Owned(encrypt_payload(state, flags, body.remaining())?),
    };
    encode_vec(&X224(secured)).map_err(|_| SecurityError::InvalidFrame)
}

fn encrypt_payload(state: &mut RdpSecurity, mut flags: Flags, data: &[u8]) -> Result<Vec<u8>, SecurityError> {
    if MAX_PER_LENGTH - BASIC_SECURITY_HEADER_SIZE - MAC_SIZE < data.len() || flags.contains(Flags::ENCRYPT) {
        return Err(SecurityError::InvalidFrame);
    }
    flags.insert(Flags::ENCRYPT);
    flags.set(Flags::SECURE_CHECKSUM, state.secure_checksum);
    let mut out = encode_vec(&BasicSecurityHeader { flags }).map_err(|_| SecurityError::InvalidFrame)?;
    sign_and_encrypt(state, data, &mut out);
    Ok(out)
}

fn sign_and_encrypt(state: &mut RdpSecurity, data: &[u8], out: &mut Vec<u8>) {
    out.reserve(MAC_SIZE + data.len());
    let count = state.secure_checksum.then_some(state.outbound.total);
    out.extend_from_slice(&state.mac(data, count));
    let start = out.len();
    out.extend_from_slice(data);
    state.encrypt(&mut out[start..]);
}

fn verify(state: &mut RdpSecurity, data: &[u8], salted: bool) -> Result<Vec<u8>, SecurityError> {
    let (mac, cipher) = data.split_at_checked(MAC_SIZE).ok_or(SecurityError::InvalidFrame)?;
    state.decrypt_checked(cipher, mac, salted)
}
