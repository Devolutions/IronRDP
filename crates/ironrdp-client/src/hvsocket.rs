//! Hyper-V socket (`AF_HYPERV`) transport to a service inside a local VM, such as the WSLg RDP server.

use std::io;

use socket2::{Domain, Protocol, SockAddr, SockAddrStorage, Socket, Type};
use uuid::Uuid;

/// `AF_HYPERV` from `ws2def.h`.
const AF_HYPERV: u16 = 34;
/// `HV_PROTOCOL_RAW` from `hvsocket.h`.
const HV_PROTOCOL_RAW: i32 = 1;

/// `SOCKADDR_HV` from `hvsocket.h`.
#[repr(C)]
struct SockAddrHv {
    family: u16,
    reserved: u16,
    vm_id: [u8; 16],
    service_id: [u8; 16],
}

/// Byte length of `SOCKADDR_HV`, as Winsock takes it.
const SOCKADDR_HV_LEN: i32 = 36;
const _: () = assert!(size_of::<SockAddrHv>() == 36);

/// Parses a GUID written with or without braces, such as a VM ID or a Hyper-V socket service ID.
pub(crate) fn parse_guid(value: &str) -> Result<Uuid, uuid::Error> {
    Uuid::parse_str(value.trim())
}

/// Connects to `service_id` inside the VM `vm_id`.
///
/// The connect is nonblocking, so dropping the returned future closes the pending socket and
/// abandons the attempt.
pub(crate) async fn connect(vm_id: Uuid, service_id: Uuid) -> io::Result<tokio::net::TcpStream> {
    let socket = Socket::new(
        Domain::from(i32::from(AF_HYPERV)),
        Type::STREAM,
        Some(Protocol::from(HV_PROTOCOL_RAW)),
    )?;
    socket.set_nonblocking(true)?;

    match socket.connect(&address(vm_id, service_id)) {
        // Winsock reports a nonblocking connect in progress as WSAEWOULDBLOCK.
        Err(error) if error.kind() != io::ErrorKind::WouldBlock => return Err(error),
        _ => {}
    }

    // Tokio has no Hyper-V socket type. Its TCP stream only reads, writes and polls the socket,
    // which Winsock handles the same way for `AF_HYPERV` stream sockets.
    // UNTESTED: nothing in the test suite reaches a Hyper-V socket. Calling a TCP-specific method
    // on this stream (peer_addr, set_nodelay, linger) fails with WSAEINVAL or WSAEAFNOSUPPORT;
    // check such a call against a live VM before adding one.
    let stream = tokio::net::TcpStream::from_std(std::net::TcpStream::from(socket))?;

    // As in `tokio::net::TcpStream::connect`: the socket turns writable once the connect
    // completes, and `SO_ERROR` says whether it failed.
    stream.writable().await?;
    if let Some(error) = stream.take_error()? {
        return Err(error);
    }

    Ok(stream)
}

/// The `SOCKADDR_HV` of `service_id` inside the VM `vm_id`.
fn address(vm_id: Uuid, service_id: Uuid) -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: `SockAddrHv` is a 36-byte `repr(C)` struct of integers, smaller and less aligned
    // than the `SOCKADDR_STORAGE` behind `storage`.
    let address = unsafe { storage.view_as::<SockAddrHv>() };
    *address = SockAddrHv {
        family: AF_HYPERV,
        reserved: 0,
        // A Windows GUID stores its first three fields little-endian.
        vm_id: vm_id.to_bytes_le(),
        service_id: service_id.to_bytes_le(),
    };
    // SAFETY: the first `SOCKADDR_HV_LEN` bytes of `storage` were initialized just above.
    unsafe { SockAddr::new(storage, SOCKADDR_HV_LEN) }
}
