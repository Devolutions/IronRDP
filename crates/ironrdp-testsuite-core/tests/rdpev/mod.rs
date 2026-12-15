//! Expected bytes come from the examples of [MS-RDPEV] section 4 where the specification has one.
//! Client decisions the specification leaves open follow the Windows App 2.0.1747.0 client, as
//! `crates/ironrdp-rdpev/PROTOCOL.md` records it.

mod client;
mod h264;
mod pdu;

use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};
use ironrdp_rdpev::pdu::Guid;

/// Decodes a hexadecimal dump with optional whitespace.
fn bytes(dump: &str) -> Vec<u8> {
    let compact: String = dump.split_whitespace().collect();
    hex::decode(compact).expect("valid hexadecimal")
}

/// Returns the GUID whose wire bytes are written in `dump`.
fn guid(dump: &str) -> Guid {
    Guid(bytes(dump).try_into().expect("16 bytes"))
}

/// Returns the channel ID and payload of each DRDYNVC data message.
fn dvc_payloads(messages: &[ironrdp_svc::SvcMessage]) -> Vec<(u32, Vec<u8>)> {
    messages
        .iter()
        .map(|message| {
            let unframed = message.encode_unframed_pdu().expect("encode DRDYNVC PDU");
            let dvc: DrdynvcClientPdu = ironrdp_core::decode(&unframed).expect("decode DRDYNVC PDU");
            let DrdynvcClientPdu::Data(data_pdu) = dvc else {
                panic!("expected DRDYNVC data");
            };
            let channel_id = data_pdu.channel_id();
            let DrdynvcDataPdu::Data(data) = data_pdu else {
                panic!("expected unsplit DRDYNVC data");
            };
            (channel_id, data.data().to_vec())
        })
        .collect()
}
