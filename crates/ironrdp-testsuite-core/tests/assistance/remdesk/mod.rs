mod client;
mod pdu;
mod server;

use std::sync::{Arc, Mutex};

use ironrdp_assistance::remdesk::RemdeskPdu;
use ironrdp_assistance::remdesk::pdu::CtlPdu;
use ironrdp_core::{decode, encode_vec};
use ironrdp_svc::SvcMessage;

/// Encodes a control message as the peer would send it.
fn ctl_bytes(ctl: CtlPdu) -> Vec<u8> {
    encode_vec(&RemdeskPdu::Ctl(ctl)).expect("encode control message")
}

/// Decodes the messages a processor returned.
fn decoded(messages: Vec<SvcMessage>) -> Vec<RemdeskPdu> {
    messages
        .into_iter()
        .map(|message| decode(&message.encode_unframed_pdu().expect("encode SVC message")).expect("decode"))
        .collect()
}

/// Decodes the messages a processor returned, which must all be control messages.
fn decoded_ctl(messages: Vec<SvcMessage>) -> Vec<CtlPdu> {
    decoded(messages)
        .into_iter()
        .map(|pdu| match pdu {
            RemdeskPdu::Ctl(ctl) => ctl,
            RemdeskPdu::Other(packet) => panic!("unexpected packet for channel {}", packet.channel_name),
        })
        .collect()
}

/// Handler that records every event it receives, shared between clones.
#[derive(Clone)]
struct Recorder<T>(Arc<Mutex<Vec<T>>>);

impl<T> Default for Recorder<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T> Recorder<T> {
    fn push(&self, value: T) {
        self.0.lock().unwrap().push(value);
    }

    fn take(&self) -> Vec<T> {
        core::mem::take(&mut *self.0.lock().unwrap())
    }
}
