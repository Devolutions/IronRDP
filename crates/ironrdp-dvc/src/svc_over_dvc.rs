//! Static virtual channel processors carried over a dynamic virtual channel.
//!
//! Some clients move a static channel's protocol onto a dynamic channel without changing its PDUs:
//! each DVC message carries one complete PDU, exactly as the static channel delivers it after
//! [3.1.5.2.2.1] Reassembly of Chunked Virtual Channel Data, and the DVC layer replaces the static
//! channel's chunking and `CHANNEL_PDU_HEADER`.
//! [`SvcOverDvc`] runs an existing [`SvcProcessor`] on such a channel.
//!
//! [3.1.5.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a542bf19-1c86-4c80-ab3e-61449653abf6

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::Any;

use ironrdp_core::{AsAny, Encode, EncodeResult, WriteCursor, ensure_size};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_svc::{SvcClientProcessor, SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};

/// Runs a static virtual channel processor on a dynamic virtual channel.
///
/// Every DVC message is handed to the processor as one complete static channel PDU, and every
/// message the processor returns is sent as one DVC message.
/// The processor's static channel name, options, and message flags do not reach the wire.
///
/// A static channel lives as long as the connection, but the server may close a dynamic channel and open it again.
/// The wrapped processor keeps its state across that, so register a factory with
/// [`DrdynvcClient::attach_dynamic_channel_factory`](crate::DrdynvcClient::attach_dynamic_channel_factory)
/// when every channel instance must start a new session, as Windows App does for device redirection.
// UNTESTED: that a server reopens these channels within one connection.
#[derive(Debug)]
pub struct SvcOverDvc<P> {
    channel_name: String,
    processor: P,
}

impl<P: SvcProcessor> SvcOverDvc<P> {
    /// Wraps `processor` for the dynamic channel named `channel_name`.
    pub fn new(channel_name: String, processor: P) -> Self {
        Self {
            channel_name,
            processor,
        }
    }

    pub fn processor(&self) -> &P {
        &self.processor
    }

    /// Returns the wrapped processor.
    ///
    /// Messages its methods return must go through [`svc_messages_to_dvc`] and then
    /// [`encode_dvc_messages`](crate::encode_dvc_messages) with this channel's ID.
    pub fn processor_mut(&mut self) -> &mut P {
        &mut self.processor
    }

    pub fn into_processor(self) -> P {
        self.processor
    }
}

impl<P: 'static> AsAny for SvcOverDvc<P> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl<P: SvcProcessor> DvcProcessor for SvcOverDvc<P> {
    fn channel_name(&self) -> &str {
        &self.channel_name
    }

    fn max_message_size(&self) -> Option<usize> {
        self.processor.max_message_size()
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let messages = self.processor.start()?;
        svc_messages_to_dvc(messages).map_err(|error| encode_err!(error))
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // No static channel PDU is empty; Windows App drops such messages on its clipboard and device redirection channels.
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        // A DVC message arrives whole, so its context is the one in force when it arrived.
        let Some(context) = self.processor.message_context() else {
            return Ok(Vec::new());
        };
        let messages = self.processor.process_with_context(context, payload)?;
        svc_messages_to_dvc(messages).map_err(|error| encode_err!(error))
    }
}

impl<P: SvcClientProcessor> DvcClientProcessor for SvcOverDvc<P> {}

impl<P: SvcServerProcessor> DvcServerProcessor for SvcOverDvc<P> {}

/// Converts messages a static channel processor returned into DVC messages, one per PDU.
pub fn svc_messages_to_dvc(messages: Vec<SvcMessage>) -> EncodeResult<Vec<DvcMessage>> {
    messages
        .into_iter()
        .map(|message| {
            let pdu = message.encode_unframed_pdu()?;
            let message: DvcMessage = Box::new(UnframedSvcPdu(pdu));
            Ok(message)
        })
        .collect()
}

/// A static channel PDU, already encoded without its `CHANNEL_PDU_HEADER`.
struct UnframedSvcPdu(Vec<u8>);

impl Encode for UnframedSvcPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "UnframedSvcPdu"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for UnframedSvcPdu {}
