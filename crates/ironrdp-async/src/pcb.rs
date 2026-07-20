use ironrdp_connector::{ConnectorResult, custom_err};
use ironrdp_core::encode_vec;
use ironrdp_pdu::pcb::{PcbVersion, PreconnectionBlob};

use crate::{Framed, FramedRead, FramedWrite};

/// Sends a version 2 Preconnection Blob carrying `payload` before the RDP handshake begins.
///
/// Hyper-V's vmconnect needs the target VM identified up front, before TLS, so the host can route
/// the connection to the right VM console; `payload` is the VM's GUID.
pub async fn send_pcb<S>(framed: &mut Framed<S>, payload: String) -> ConnectorResult<()>
where
    S: Sync + FramedRead + FramedWrite,
{
    let pcb = PreconnectionBlob {
        version: PcbVersion::V2,
        id: 0,
        v2_payload: Some(payload),
    };

    let encoded = encode_vec(&pcb).map_err(|e| custom_err!("encode Preconnection Blob", e))?;

    framed
        .write_all(&encoded)
        .await
        .map_err(|e| custom_err!("write Preconnection Blob", e))?;

    Ok(())
}
