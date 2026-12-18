//! Expected messages and behavior come from the Windows App 2.0.1747.0 client, the reference implementation of these
//! channels, as `crates/ironrdp-teamsredir/PROTOCOL.md` records it.

mod slimcore;
mod webrtc;
mod webview;

use ironrdp_core::encode_vec;
use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};

const CHANNEL_ID: u32 = 5;

/// Encodes the messages a dynamic channel processor returned.
fn encoded(messages: &[ironrdp_dvc::DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

/// Returns the channel payloads of DRDYNVC messages, checking that each targets the test channel.
fn dvc_payloads(messages: &[ironrdp_svc::SvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| {
            let unframed = message.encode_unframed_pdu().expect("encode DRDYNVC PDU");
            let dvc: DrdynvcClientPdu = ironrdp_core::decode(&unframed).expect("decode DRDYNVC PDU");
            let DrdynvcClientPdu::Data(data_pdu) = dvc else {
                panic!("expected DRDYNVC data");
            };
            assert_eq!(data_pdu.channel_id(), CHANNEL_ID);
            let DrdynvcDataPdu::Data(data) = data_pdu else {
                panic!("expected unsplit DRDYNVC data");
            };
            data.data().to_vec()
        })
        .collect()
}

/// Splits a NUL-terminated JSON message and parses its text.
fn nul_terminated_json(message: &[u8]) -> serde_json::Value {
    let (terminator, text) = message.split_last().expect("non-empty message");
    assert_eq!(*terminator, 0, "message must end with a NUL terminator");
    serde_json::from_slice(text).expect("message is JSON")
}
