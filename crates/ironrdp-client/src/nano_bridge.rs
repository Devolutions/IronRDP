//! RDP over the UDP side of a Nano TCP/UDP channel bridge.
//!
//! Off by default.
//! The `ironrdp_nano_bridge:s:<host>:<port>` property names the UDP endpoint of a bridge; the client then opens the
//! bridge (MTU prober, keepalive, URCP rate controller and an ordered stream), runs the whole RDP connection over it,
//! and falls back to the direct TCP connection if the bridge does not open or the connection sequence fails over it.
//! `ironrdp_nano_bridge_connection_id:i:<id>` sets the connection ID the bridge's TCP side would have agreed; without
//! it the client picks one at random.
//! DTLS is not used: the RDP connection's own TLS protects the stream, and the bridge's DTLS pins the certificate of
//! a TCP/TLS connection that a direct client does not have.

use core::net::SocketAddr;
use core::time::Duration;

use ironrdp_rdpnano_tokio::bridge::{BridgeDtls, BridgeOptions, BridgeStream, UdpPeer, connect_bridge};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::config::Config;

/// `.rdp` property naming the bridge's UDP endpoint.
pub const BRIDGE_PROPERTY: &str = "ironrdp_nano_bridge";

/// `.rdp` property setting the bridge connection ID.
pub const CONNECTION_ID_PROPERTY: &str = "ironrdp_nano_bridge_connection_id";

/// Budget of the prober exchange.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens the bridge the configuration names, or returns `None` to continue over TCP.
pub(crate) async fn open(config: &Config) -> Option<(BridgeStream, SocketAddr)> {
    let endpoint = config.properties().get::<&str>(BRIDGE_PROPERTY)?.to_owned();
    match open_endpoint(&endpoint, connection_id(config)).await {
        Ok(opened) => {
            info!(%endpoint, mtu = opened.0.mtu(), "Opened the Nano bridge");
            Some(opened)
        }
        Err(error) => {
            warn!(%endpoint, %error, "Nano bridge unavailable; continuing over TCP");
            None
        }
    }
}

fn connection_id(config: &Config) -> u16 {
    config
        .properties()
        .get::<i64>(CONNECTION_ID_PROPERTY)
        .and_then(|id| u16::try_from(id).ok())
        .filter(|id| *id != 0)
        .unwrap_or_else(|| {
            // The Windows App client draws its IDs uniformly from 1..=65535.
            let random = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_nanos())
                .unwrap_or(1);
            u16::try_from(random % 65_535 + 1).unwrap_or(1)
        })
}

async fn open_endpoint(endpoint: &str, connection_id: u16) -> std::io::Result<(BridgeStream, SocketAddr)> {
    let peer = tokio::net::lookup_host(endpoint)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "bridge endpoint does not resolve"))?;
    let bind: SocketAddr = if peer.is_ipv6() {
        (core::net::Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (core::net::Ipv4Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(bind).await?;
    let local = socket.local_addr()?;
    debug!(%peer, connection_id, "Probing the Nano bridge");
    let mut options = BridgeOptions::new(connection_id, BridgeDtls::Disabled);
    options.open_timeout = OPEN_TIMEOUT;
    let stream = connect_bridge(UdpPeer::connected(socket, peer), options).await?;
    Ok((stream, local))
}
