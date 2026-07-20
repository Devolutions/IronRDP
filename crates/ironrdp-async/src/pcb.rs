use ironrdp_connector::ConnectorResult;
use ironrdp_pdu::pcb::PcbVersion;

use crate::{Framed, FramedRead, FramedWrite};

/// Sends a v2 preconnection blob PDU carrying `payload` (e.g. a Hyper-V VM ID).
///
/// This must be written before the RDP handshake begins, so the server can route the connection
/// (for vmconnect, to the target VM's console) before anything else is exchanged.
pub async fn send_pcb<S>(framed: &mut Framed<S>, payload: String) -> ConnectorResult<()>
where
    S: Sync + FramedRead + FramedWrite,
{
    let pcb_pdu = ironrdp_pdu::pcb::PreconnectionBlob {
        id: 0,
        version: PcbVersion::V2,
        v2_payload: Some(payload),
    };

    let buf = ironrdp_core::encode_vec(&pcb_pdu)
        .map_err(|e| ironrdp_connector::custom_err!("encode PreconnectionBlob PDU", e))?;

    framed
        .write_all(&buf)
        .await
        .map_err(|e| ironrdp_connector::custom_err!("write PCB PDU", e))?;

    Ok(())
}
