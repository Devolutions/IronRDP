mod client;
mod pdu;
mod server;

use std::sync::{Arc, Mutex};

use ironrdp_assistance::remdesk::RemdeskPdu;
use ironrdp_assistance::remdesk::pdu::CtlPdu;
use ironrdp_core::{decode, encode_vec};
use ironrdp_svc::SvcMessage;

/// `REMOTEDESKTOP_CHANNELBUFHEADER` and `ChannelName` of an `RC_CTL` packet whose data is `data_len` bytes.
fn rc_ctl_header(data_len: u8) -> Vec<u8> {
    let mut header = vec![
        0x0E, 0x00, 0x00, 0x00, // ChannelNameLen: 14 bytes
        data_len, 0x00, 0x00, 0x00, // DataLen
    ];
    // ChannelName: "RC_CTL" and its null terminator, in UTF-16LE
    header.extend_from_slice(&[
        0x52, 0x00, 0x43, 0x00, 0x5F, 0x00, 0x43, 0x00, 0x54, 0x00, 0x4C, 0x00, 0x00, 0x00,
    ]);
    header
}

fn with_header(data: &[u8]) -> Vec<u8> {
    let mut bytes = rc_ctl_header(u8::try_from(data.len()).unwrap());
    bytes.extend_from_slice(data);
    bytes
}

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
