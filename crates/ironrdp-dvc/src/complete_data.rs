use alloc::vec::Vec;
use core::cmp;

use ironrdp_bulk::rdp8::Rdp8Decompressor;
use ironrdp_core::{DecodeResult, cast_length, invalid_field_err, other_err};
use tracing::error;

use crate::pdu::DrdynvcDataPdu;

/// Largest reassembled DVC message accepted when nothing sets a limit for the channel.
///
/// Keeps a peer from holding memory by declaring a huge total in a `DataFirst` PDU and never completing it.
/// 64 MiB is a local resource policy, not a protocol value: [MS-RDPEDYC 2.2.3.1] DVC Data First PDU
/// (`DYNVC_DATA_FIRST`) lets its `Length` field be up to 32 bits wide, and the spec sets no smaller bound.
/// Raise it for one channel with [`DvcProcessor::max_message_size`](crate::DvcProcessor::max_message_size).
/// Raise it for every channel whose processor sets none with
/// [`DrdynvcClient::with_max_message_size`](crate::DrdynvcClient::with_max_message_size) or
/// [`DrdynvcServer::with_max_message_size`](crate::DrdynvcServer::with_max_message_size).
///
/// [MS-RDPEDYC 2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/69377767-56a6-4ab8-996b-7758676e9261
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// What one data PDU does to a channel's message reassembly.
#[derive(Debug)]
pub(crate) enum Reassembly {
    /// The message needs more fragments.
    Pending,
    /// A whole message.
    Complete(Vec<u8>),
    /// The message, of the size it declared in a `DataFirst` PDU or arrived with unfragmented, is over the channel's
    /// limit, and nothing of it is kept.
    /// The caller closes the channel, so the rest of the message is never taken for messages of its own.
    TooLarge(usize),
}

#[derive(Debug)]
pub(crate) struct CompleteData {
    total_size: Option<usize>,
    data: Vec<u8>,
    /// MS-RDPEDYC 3.1.5.2.5: each channel has its own decompression context, created when
    /// the channel first receives compressed data.
    decompressor: Option<Rdp8Decompressor>,
    /// Set once decompression fails. The history may have advanced partway through the bad
    /// block, so it no longer matches the sender's and cannot decode anything after it.
    decompression_failed: bool,
}

impl CompleteData {
    pub(crate) fn new() -> Self {
        Self {
            total_size: None,
            data: Vec::new(),
            decompressor: None,
            decompression_failed: false,
        }
    }

    /// Adds one data PDU to the channel's message, which is never reassembled past `max_message_size`.
    ///
    /// A message over the limit, declared or received, is refused here for every caller, so each one must handle
    /// [`Reassembly::TooLarge`].
    /// A refused message is never stored, and a new `DataFirst` drops any earlier partial message first.
    /// Drops any partial message when processing fails, so a rejected sequence retains nothing.
    pub(crate) fn process_data(&mut self, max_message_size: usize, pdu: DrdynvcDataPdu) -> DecodeResult<Reassembly> {
        let result = self.process_pdu(max_message_size, pdu);
        if result.is_err() {
            self.clear();
        }
        result
    }

    fn process_pdu(&mut self, max_message_size: usize, pdu: DrdynvcDataPdu) -> DecodeResult<Reassembly> {
        match pdu {
            DrdynvcDataPdu::DataFirst(data_first) => {
                let total_size = data_first.length();
                self.process_data_first(max_message_size, total_size, data_first.into_data())
            }
            DrdynvcDataPdu::Data(data) => self.process_data_block(max_message_size, data.into_data()),
            DrdynvcDataPdu::DataFirstCompressed(data_first) => {
                let data = self.decompress(data_first.data())?;
                self.process_data_first(max_message_size, data_first.length(), data)
            }
            DrdynvcDataPdu::DataCompressed(data) => {
                let data = self.decompress(data.data())?;
                self.process_data_block(max_message_size, data)
            }
        }
    }

    fn decompress(&mut self, compressed: &[u8]) -> DecodeResult<Vec<u8>> {
        if self.decompression_failed {
            return Err(invalid_field_err!(
                "DVC compressed data",
                "data",
                "the channel's decompression history is out of sync after an earlier error"
            ));
        }

        let decompressor = self.decompressor.get_or_insert_with(Rdp8Decompressor::new_lite);
        let mut data = Vec::new();
        if let Err(e) = decompressor.decompress(compressed, &mut data) {
            self.decompression_failed = true;
            return Err(other_err!("DVC compressed data", source: e));
        }
        Ok(data)
    }

    fn process_data_first(
        &mut self,
        max_message_size: usize,
        total_size: u32,
        data: Vec<u8>,
    ) -> DecodeResult<Reassembly> {
        let total_data_size: DecodeResult<_> = cast_length!("DataFirstPdu::length", total_size);
        let total_data_size = total_data_size?;
        if self.total_size.is_some() {
            error!("Incomplete DVC message, it will be skipped");
            self.clear();
        }

        if max_message_size < total_data_size {
            return Ok(Reassembly::TooLarge(total_data_size));
        }

        if data.len() > total_data_size {
            return Err(invalid_field_err!(
                "DataFirstPdu::data",
                "fragment exceeds advertised DVC message size"
            ));
        }

        if total_data_size == data.len() {
            return Ok(Reassembly::Complete(data));
        }

        // INVARIANT: `total_size`, and so the reassembled message, is at most the limit checked above.
        self.total_size = Some(total_data_size);
        self.data = data;
        Ok(Reassembly::Pending)
    }

    fn process_data_block(&mut self, max_message_size: usize, mut data: Vec<u8>) -> DecodeResult<Reassembly> {
        let Some(total_size) = self.total_size else {
            // The message is not fragmented.
            if max_message_size < data.len() {
                return Ok(Reassembly::TooLarge(data.len()));
            }
            return Ok(Reassembly::Complete(data));
        };

        // The message is fragmented and needs to be reassembled.
        match self.data.len().checked_add(data.len()) {
            Some(actual_data_length) => {
                match actual_data_length.cmp(&total_size) {
                    cmp::Ordering::Less => {
                        // this is one of the fragmented messages, just append it
                        self.data.append(&mut data);
                        Ok(Reassembly::Pending)
                    }
                    cmp::Ordering::Equal => {
                        // this is the last fragmented message, need to return the whole reassembled message
                        self.data.append(&mut data);
                        self.total_size = None;
                        Ok(Reassembly::Complete(core::mem::take(&mut self.data)))
                    }
                    cmp::Ordering::Greater => {
                        error!("Actual DVC message size is greater than expected total DVC message size");
                        self.clear();
                        Err(invalid_field_err!(
                            "DataPdu::data",
                            "fragment exceeds advertised DVC message size"
                        ))
                    }
                }
            }
            _ => {
                self.clear();
                Err(invalid_field_err!("DVC message", "data", "overflow occurred"))
            }
        }
    }

    fn clear(&mut self) {
        self.total_size = None;
        // Release the allocation: a rejected partial message can be tens of MiB, and
        // keeping it would let a peer pin that memory for the rest of the session.
        self.data = Vec::new();
    }
}
