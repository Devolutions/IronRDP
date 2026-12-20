//! Expected bytes come from the protocol examples of [MS-RDPEXPS] section 4 where the specification has one,
//! and otherwise from the Windows App 2.0.1747.0 client as `crates/ironrdp-rdpexps/PROTOCOL.md` records it.

mod driver;
mod ticket;

use ironrdp_core::encode_vec;
use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};

const CHANNEL_ID: u32 = 7;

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

/// Concatenates byte groups, so a test can annotate each field of a message.
fn bytes(fields: &[&[u8]]) -> Vec<u8> {
    fields.concat()
}
