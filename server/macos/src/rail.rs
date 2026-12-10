//! The server side of the RAIL static virtual channel ([MS-RDPERP] 2.1).
//!
//! The processor validates the direction of each client PDU and hands it to the controller; replies that depend on
//! native outcomes are written later through the server event loop.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/

use core::sync::atomic::Ordering;

use ironrdp_acceptor::Acceptor;
use ironrdp_core::{ReadCursor, impl_as_any};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::{PduResult, pdu_other_err};
use ironrdp_rail::{HandshakePdu, RailPdu, RailPduDirection};
use ironrdp_server::StaticChannelFactory;
use ironrdp_svc::{ChannelFlags, SvcMessage, SvcProcessor, SvcServerProcessor};
use tokio::sync::mpsc;
use tracing::warn;

use crate::controller::{ControllerEvent, GENERATION};

pub(crate) const CHANNEL: [u8; 8] = *b"rail\0\0\0\0";
/// Build number reported in the Handshake PDU; Windows Server 2008 R2 SP1 is the lowest build with all features the
/// server uses ([MS-RDPERP] 2.2.2.2.1).
const BUILD_NUMBER: u32 = 7601;
/// Largest inbound RAIL message, a bound on fragment reassembly.
const MAX_MESSAGE_SIZE: usize = 64 * 1024;

pub(crate) struct RailFactory {
    pub(crate) controller: mpsc::Sender<ControllerEvent>,
}

impl StaticChannelFactory for RailFactory {
    fn attach(&self, acceptor: &mut Acceptor) {
        let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        acceptor.attach_static_channel(RailServer {
            generation,
            controller: self.controller.clone(),
        });
    }
}

#[derive(Debug)]
struct RailServer {
    generation: u64,
    controller: mpsc::Sender<ControllerEvent>,
}

impl_as_any!(RailServer);

impl SvcProcessor for RailServer {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(&CHANNEL)
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        let handshake = RailPdu::Handshake(HandshakePdu {
            build_number: BUILD_NUMBER,
        });
        Ok(vec![
            SvcMessage::from(handshake).with_flags(ChannelFlags::SHOW_PROTOCOL),
        ])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let pdu: RailPdu = ironrdp_core::decode_cursor(&mut ReadCursor::new(payload))
            .map_err(|e| pdu_other_err!("decode RAIL PDU", source: e))?;
        if pdu.validate_direction(RailPduDirection::ClientToServer).is_err() {
            warn!(?pdu, "Ignoring a server-to-client RAIL PDU sent by the client");
            return Ok(Vec::new());
        }
        if self
            .controller
            .try_send(ControllerEvent::Rail {
                generation: self.generation,
                pdu,
            })
            .is_err()
        {
            warn!("Controller is backlogged; dropping a RAIL PDU");
        }
        Ok(Vec::new())
    }
}

impl SvcServerProcessor for RailServer {}
