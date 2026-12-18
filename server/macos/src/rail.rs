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
use ironrdp_rail::{ClientStatusPdu, HandshakeExPdu, RailPdu, RailPduDirection};
use ironrdp_server::StaticChannelFactory;
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcServerProcessor};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};

use crate::controller::{ControllerEvent, GENERATION};

pub(crate) const CHANNEL: [u8; 8] = *b"rail\0\0\0\0";
/// Server build number reported in the RAIL handshake.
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
            handshake: Handshake::Waiting,
        });
    }
}

#[derive(Debug)]
struct RailServer {
    generation: u64,
    controller: mpsc::Sender<ControllerEvent>,
    handshake: Handshake,
}

#[derive(Debug)]
enum Handshake {
    Waiting,
    EarlyStatus(ClientStatusPdu),
    Complete,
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
        self.handshake = Handshake::Waiting;
        debug!(generation = self.generation, "Starting RAIL channel with HandshakeEx");
        let handshake = RailPdu::HandshakeEx(HandshakeExPdu {
            build_number: BUILD_NUMBER,
            flags: HandshakeExPdu::HIDEF | HandshakeExPdu::SNAP_ARRANGE,
        });
        // MS-RDPERP 1.5 requires header visibility at the server, not at the client.
        // With SHOW_PROTOCOL, mstsc ignores the handshake and never requests its app.
        Ok(vec![SvcMessage::from(handshake)])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let pdu: RailPdu = ironrdp_core::decode_cursor(&mut ReadCursor::new(payload))
            .map_err(|e| pdu_other_err!("decode RAIL PDU", source: e))?;
        trace!(generation = self.generation, order = ?pdu.order_type(), bytes = payload.len(), "Received RAIL order");
        if pdu.validate_direction(RailPduDirection::ClientToServer).is_err() {
            warn!(order = ?pdu.order_type(), "Ignoring a server-to-client RAIL PDU sent by the client");
            return Ok(Vec::new());
        }
        let pdu = match pdu {
            RailPdu::Handshake(_) => {
                let previous = core::mem::replace(&mut self.handshake, Handshake::Complete);
                let Handshake::EarlyStatus(status) = previous else {
                    return Ok(Vec::new());
                };
                RailPdu::ClientStatus(status)
            }
            // mstsc sends Client Status first, but MS-RDPERP 3.1.5.2 defers processing until Handshake.
            RailPdu::ClientStatus(status) if matches!(self.handshake, Handshake::Waiting) => {
                self.handshake = Handshake::EarlyStatus(status);
                return Ok(Vec::new());
            }
            pdu if matches!(self.handshake, Handshake::Complete) => pdu,
            _ => return Err(pdu_other_err!("expected client RAIL handshake")),
        };
        let required = matches!(pdu, RailPdu::ClientStatus(_) | RailPdu::Execute(_));
        match self.controller.try_send(ControllerEvent::Rail {
            generation: self.generation,
            pdu,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) if !required => {
                warn!("Controller is backlogged; dropping a RAIL window control");
            }
            Err(_) => return Err(pdu_other_err!("RAIL controller queue unavailable")),
        }
        Ok(Vec::new())
    }
}

impl SvcServerProcessor for RailServer {}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: spec MS-RDPERP §2.2.2.2.3 HandshakeEx PDU and §3.3.5.2.1.2 Sending HandshakeEx PDU
    #[test]
    fn enhanced_session_starts_with_hidef_handshake() {
        let (controller, _rx) = mpsc::channel(1);
        let mut server = RailServer {
            generation: 1,
            controller,
            handshake: Handshake::Waiting,
        };
        let messages = server.start().unwrap();
        let chunks = ironrdp_svc::StaticVirtualChannel::chunkify(messages).unwrap();
        let chunk = chunks[0].filled();
        // oracle: reference Windows 11 mstsc 10.0.26100.8875 ignores HandshakeEx with SHOW_PROTOCOL.
        assert_eq!(chunk[4] & 0x10, 0);
        let bytes = &chunk[8..];
        assert_eq!(&bytes[..4], &[0x13, 0, 12, 0]);
        assert_eq!(bytes[8] & 5, 5);
    }

    // oracle: reference Windows 11 mstsc 10.0.26100.8875 replies to HandshakeEx with Client Status first.
    #[test]
    fn mstsc_client_status_is_delivered_only_after_the_handshake() {
        let (controller, mut rx) = mpsc::channel(2);
        let mut server = RailServer {
            generation: 1,
            controller,
            handshake: Handshake::Waiting,
        };
        server.start().unwrap();
        server.process(&[0x0b, 0, 8, 0, 0xf5, 3, 0, 0]).unwrap();
        assert!(rx.try_recv().is_err());
        server.process(&[5, 0, 8, 0, 0xf4, 0x65, 0, 0]).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(ControllerEvent::Rail {
                pdu: RailPdu::ClientStatus(ClientStatusPdu { flags: 1013 }),
                ..
            })
        ));
        server.process(&execute()).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(ControllerEvent::Rail {
                pdu: RailPdu::Execute(_),
                ..
            })
        ));
    }

    // oracle: spec MS-RDPERP §3.1.5.2 Processing Handshake PDU
    #[test]
    fn execute_before_client_handshake_never_reaches_the_controller() {
        let (controller, mut rx) = mpsc::channel(1);
        let mut server = RailServer {
            generation: 1,
            controller,
            handshake: Handshake::Waiting,
        };
        server.start().unwrap();
        let _ = server.process(&execute());
        assert!(rx.try_recv().is_err());
    }

    fn execute() -> Vec<u8> {
        ironrdp_core::encode_vec(&RailPdu::Execute(ironrdp_rail::ExecutePdu {
            flags: 0,
            executable: "||fixture".into(),
            working_directory: String::new(),
            arguments: String::new(),
        }))
        .unwrap()
    }
}
