// FIXME: tests in this module can probably be rewritten to be much shorter using the ironrdp-client crate.

use core::error::Error as _;
use core::net::{Ipv4Addr, SocketAddr};
use core::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use ironrdp::connector;
use ironrdp::core::{Encode as _, encode_vec, impl_as_any};
use ironrdp::displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::echo::client::EchoClient;
use ironrdp::pdu::bitmap::{BitmapData, BitmapUpdateData, Compression};
use ironrdp::pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp::pdu::geometry::{InclusiveRectangle, Rectangle as _};
use ironrdp::pdu::rdp::capability_sets::{GeneralExtraFlags, InputFlags, MajorPlatformType, MinorPlatformType};
use ironrdp::pdu::rdp::client_info::{ClientInfoFlags, CompressionType as PduCompressionType, PerformanceFlags};
use ironrdp::pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu,
};
use ironrdp::pdu::rdp::refresh_rectangle::RefreshRectanglePdu;
use ironrdp::pdu::rdp::server_error_info::{
    ErrorInfo, ProtocolIndependentCode, ProtocolIndependentConnectionBrokerCode, ProtocolIndependentLicensingCode,
    RdpSpecificCode,
};
use ironrdp::pdu::rdp::session_info::{
    InfoData, InfoType, LogonInfoVersion1, LogonInfoVersion2, SaveSessionInfoPdu, ServerAutoReconnect,
};
use ironrdp::pdu::x224::{X224, X224Data};
use ironrdp::pdu::{self, gcc};
use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd, RdpsndClientHandler, RdpsndDvc};
use ironrdp::rdpsnd::pdu::{AudioFormat, PitchPdu, VolumePdu, WaveFormat};
use ironrdp::rdpsnd::server::{
    NegotiatedFormat, RdpsndError, RdpsndServer, RdpsndServerHandler, RdpsndServerMessage, RdpsndTransport,
};
use ironrdp::server::{
    self, Acceptor, DesktopSize, DisplayContext, DisplayUpdate, KeyboardEvent, MouseEvent, PixelFormat, RdpServer,
    RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerErrorExt as _, ServerEvent, ServerResult,
    StaticChannelFactory, TlsIdentityCtx,
};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{self, ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp::svc::{StaticChannelSet, SvcMessage, SvcProcessor, SvcProcessorMessages, SvcServerProcessor};
use ironrdp_async::{Framed, FramedWrite as _};
use ironrdp_bulk::{BulkCompressor, CompressionType as BulkCompressionType, flags as bulk_flags};
use ironrdp_core::{ReadCursor, decode, decode_cursor};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitySet, GfxPdu};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    Capabilities, CoreCapability, CoreCapabilityKind, DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse,
    MajorFunction, MinorFunction, NtStatus, ServerDeviceAnnounceResponse, ServerDriveIoRequest, VERSION_MAJOR,
    VERSION_MINOR_12, VersionAndIdPdu, VersionAndIdPduKind,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend, RdpdrBackendFactory, RdpdrBackendProduct, RdpdrDrive};
use ironrdp_rdpeusb::client::{
    DeviceManagerBackend, UrbdrcControlClient, UrbdrcDeviceBackend, UrbdrcDeviceClient, UrbdrcListener,
};
use ironrdp_rdpeusb::io::device::{
    DeviceInfo, UsbClassCodes, UsbConnectionSpeed, UsbDeviceDescriptorInfo, UsbDeviceLocation,
};
use ironrdp_rdpeusb::io::{
    DeviceText, InternalIoControlPacket, IoControlCompletionResult, IoControlPacket, RequestId,
    TransferInCompletionResult, TransferInPacket, TransferOutCompletionResult, TransferOutPacket,
};
use ironrdp_rdpeusb::pdu::completion::ts_urb_result::{TsUrbResult, TsUrbResultHeader};
use ironrdp_server::{
    DeviceFactory, GfxContext, GfxServerFactory, MAX_FASTPATH_UPDATE_SIZE, RdpUsbDeviceAnnounceInfo, ServerEventSender,
    SoundServerFactory, UsbDeviceHandle, UsbRedirDevice, UsbRequestCompletion,
};
use ironrdp_testsuite_extra as _;
use ironrdp_tls::TlsStream;
use ironrdp_tokio::TokioStream;
use ironrdp_usb::BcdVersion;
use ironrdp_usb::control::{GetDescriptorRequest, Recipient};
use ironrdp_usb::descriptor::descriptor_type;
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex, oneshot};
use tokio_rustls::rustls::NamedGroup;
use tokio_rustls::rustls::crypto::{SupportedKxGroup, aws_lc_rs::kx_group};
use tracing::debug;

const DESKTOP_WIDTH: u16 = 1024;
const DESKTOP_HEIGHT: u16 = 768;
const USERNAME: &str = "";
const PASSWORD: &str = "";
const RDPDR_DEVICE_ID: u32 = 1;
const RDPDR_CLIENT_ID: u32 = 0x1234;
const RDPDR_COMPLETION_ID: u32 = 1;
#[cfg(windows)]
const RDPDR_READ_LENGTH: u32 = 32 * 1024;

// oracle: mutant quit not queuing ServerEvent::Quit
#[tokio::test]
async fn server_handle_quit_stops_the_listener() {
    let mut server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    handle.quit("shutdown requested").unwrap();

    tokio::time::timeout(Duration::from_secs(2), server.run())
        .await
        .expect("quit must stop the listener")
        .unwrap();
}

// oracle: mutant shutdown not queuing ServerEvent::Shutdown, or the accept loop ignoring it
#[tokio::test]
async fn server_handle_shutdown_stops_an_idle_listener() {
    let mut server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    handle.shutdown("shutdown requested").unwrap();

    tokio::time::timeout(Duration::from_secs(2), server.run())
        .await
        .expect("shutdown must stop the listener")
        .unwrap();
}

// oracle: mutant session handling ServerEvent::Shutdown like ServerEvent::Quit, which leaves the listener running
#[tokio::test]
async fn server_handle_shutdown_during_a_session_also_stops_the_listener() {
    let (mut server, _display_tx) = hybrid_server();
    let handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        handle.shutdown("stop serving").unwrap();
        while client.read_pdu().await.is_ok() {}
        // A client closes its side once it has read the end of the stream, which ends the server's wait for it.
        drop(client);
        server_task.await.unwrap().unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("one shutdown must disconnect the client and stop the listener");
}

// oracle: mutant serve going on to the connection that took the session over after a shutdown
#[tokio::test]
async fn server_handle_shutdown_drops_a_connection_that_takes_the_session_over() {
    // Hybrid security defaults to ConnectionPolicy::Preempt.
    let (mut server, _display_tx) = hybrid_server();
    let handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut first, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        // The session reads the shutdown and ends its side, then waits for this client to close, which it does not.
        handle.shutdown("stop serving").unwrap();
        while first.read_pdu().await.is_ok() {}

        // A client that authenticates meanwhile takes the session over, and is dropped with it.
        let second = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
            |stream| stream,
        )
        .await;
        assert!(
            second.is_err(),
            "the connection that took the session over must not get a session of its own"
        );

        server_task.await.unwrap().unwrap();
        drop(first);
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("shutdown must stop the server and drop the connection that took the session over");
}

// oracle: mutant client loop reading no server events while writes are stalled
#[tokio::test]
async fn server_handle_shutdown_does_not_wait_for_a_client_that_stopped_reading() {
    let (mut server, display_tx) = hybrid_server();
    let handle = server.handle().clone();
    let (mut source, addr, paused, _unpaused) = gated_listener_source().await;
    let blocked = Arc::clone(&source.blocked);

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.serve(&mut source).await });
        let (client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        // The client stops reading, so the server's next write never completes.
        paused.store(true, Ordering::Release);
        display_tx
            .send(DisplayUpdate::HidePointer)
            .expect("send pointer update");
        assert!(
            poll_until(|| blocked.load(Ordering::Acquire)).await,
            "the display update write stalled"
        );

        handle.shutdown("stop serving").unwrap();
        server_task.await.unwrap().unwrap();
        drop(client);
    }));
    // The server gives a client that does not read five seconds to take the last PDUs.
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("shutdown must stop the server while a write to the client is stalled");
}

// oracle: mutant stalled client loop waiting for a new event while a shutdown is already staged
#[tokio::test]
async fn server_handle_shutdown_staged_behind_a_deferred_event_stops_a_stalled_session() {
    let (mut server, _display_tx) = hybrid_server();
    let events = server.event_sender().clone();
    let (mut source, addr, paused, _unpaused) = gated_listener_source().await;

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.serve(&mut source).await });
        let (client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        // One batch: the cookie's write stalls, the sound event waits for it, and the shutdown is staged behind the
        // sound event.
        paused.store(true, Ordering::Release);
        events
            .send(ServerEvent::SetAutoReconnectCookie(Some(ServerAutoReconnect {
                logon_id: 1,
                random_bits: [0x11; 16],
            })))
            .unwrap();
        events
            .send(ServerEvent::Rdpsnd(RdpsndServerMessage::SetVolume {
                left: 1,
                right: 1,
            }))
            .unwrap();
        events.send(ServerEvent::Shutdown("stop serving".to_owned())).unwrap();

        server_task.await.unwrap().unwrap();
        drop(client);
    }));
    // The server gives a client that does not read five seconds to take the last PDUs.
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("a staged shutdown must stop the server while a write to the client is stalled");
}

// oracle: mutant client loop dropping or reordering server events it reads while writes are stalled
#[tokio::test]
async fn events_read_while_writes_are_stalled_are_dispatched_in_order() {
    let (mut server, display_tx) = hybrid_server();
    let handle = server.handle().clone();
    let events = server.event_sender().clone();
    let (mut source, addr, paused, unpaused) = gated_listener_source().await;
    let blocked = Arc::clone(&source.blocked);

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.serve(&mut source).await });
        let (mut client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        paused.store(true, Ordering::Release);
        display_tx
            .send(DisplayUpdate::HidePointer)
            .expect("send pointer update");
        assert!(
            poll_until(|| blocked.load(Ordering::Acquire)).await,
            "the display update write stalled"
        );
        for logon_id in [1, 2] {
            events
                .send(ServerEvent::SetAutoReconnectCookie(Some(ServerAutoReconnect {
                    logon_id,
                    random_bits: [0x22; 16],
                })))
                .unwrap();
        }
        // The sends woke the server task, and this wait lets it read them on this single-threaded runtime.
        // Its write cannot resume before the gate opens below, so it reads them while the write is stalled.
        tokio::time::sleep(Duration::from_millis(200)).await;

        paused.store(false, Ordering::Release);
        unpaused.notify_waiters();
        // A request wakes the server, whose stalled write then goes on.
        handle.local_addr().await.unwrap();

        let mut logon_ids = Vec::new();
        while logon_ids.len() < 2 {
            let (_, frame) = client.read_pdu().await.expect("read PDU");
            if let Some(SaveSessionInfoPdu {
                info_data: InfoData::LogonExtended(extended),
                ..
            }) = save_session_info(&frame)
            {
                logon_ids.extend(extended.auto_reconnect.map(|cookie| cookie.logon_id));
            }
        }
        assert_eq!(logon_ids, [1, 2], "the cookies arrive in the order they were queued");

        handle.shutdown("test done").unwrap();
        while client.read_pdu().await.is_ok() {}
        drop(client);
        server_task.await.unwrap().unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("the events read during the stall must be dispatched once it ends");
}

/// A [`GatedListenerSource`] on an ephemeral port, with its address, its pause flag and its resume notification.
async fn gated_listener_source() -> (
    GatedListenerSource,
    SocketAddr,
    Arc<AtomicBool>,
    Arc<tokio::sync::Notify>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let paused = Arc::new(AtomicBool::new(false));
    let unpaused = Arc::new(tokio::sync::Notify::new());
    let source = GatedListenerSource {
        listener,
        paused: Arc::clone(&paused),
        blocked: Arc::new(AtomicBool::new(false)),
        unpaused: Arc::clone(&unpaused),
    };
    (source, addr, paused, unpaused)
}

/// A [`server::ConnectionSource`] over a TCP listener whose connections stall their writes while `paused` is set.
struct GatedListenerSource {
    listener: TcpListener,
    paused: Arc<AtomicBool>,
    blocked: Arc<AtomicBool>,
    unpaused: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl server::ConnectionSource for GatedListenerSource {
    type Stream = WriteGate<TcpStream>;

    async fn accept(&mut self) -> std::io::Result<Option<server::IncomingConnection<Self::Stream>>> {
        let (stream, peer) = self.listener.accept().await?;
        let gated = WriteGate {
            inner: stream,
            paused: Arc::clone(&self.paused),
            blocked: Arc::clone(&self.blocked),
            unpaused: Arc::clone(&self.unpaused),
        };
        Ok(Some(server::IncomingConnection::new(
            gated,
            server::TransportTls::Managed,
            Some(peer),
        )))
    }
}

// oracle: mutant local_addr discarding the event loop's address reply
#[tokio::test]
async fn server_handle_local_addr_reports_the_bound_listener() {
    let mut server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    let requests = async {
        let addr = handle.local_addr().await.unwrap().expect("run binds a listener");
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0, "the OS must assign an ephemeral port");
        handle.quit("address received").unwrap();
    };

    tokio::time::timeout(Duration::from_secs(2), async {
        let (result, ()) = tokio::join!(server.run(), requests);
        result.unwrap();
    })
    .await
    .expect("address query and shutdown must finish");
}

// oracle: mutant set_credentials not queuing ServerEvent::SetCredentials
#[tokio::test]
async fn server_handle_set_credentials_applies_to_the_next_connection() {
    let (mut server, _display_tx) = hybrid_server();
    let handle = server.handle().clone();
    handle
        .set_credentials(server::Credentials {
            username: "alice".to_owned(),
            password: "first password".to_owned(),
            domain: None,
        })
        .unwrap();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(
                connector::Config {
                    credentials: connector::Credentials::UsernamePassword {
                        username: "alice".to_owned(),
                        password: "first password".to_owned(),
                    },
                    ..hybrid_client_config()
                },
                client_addr,
            )
        })
        .await;

        assert_eq!(handle.local_addr().await.unwrap(), Some(addr));
        handle.quit("disconnect authenticated client").unwrap();
        while client.read_pdu().await.is_ok() {}
        // A client closes its side once it has read the end of the stream, which ends the server's wait for it.
        drop(client);
        assert_eq!(handle.local_addr().await.unwrap(), Some(addr));
        handle.quit("stop idle listener").unwrap();
        server_task.await.unwrap().unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("credential updates and shutdown must finish");
}

// oracle: the acceptor's Server Core Data announces RdpVersion::V5_PLUS (ironrdp-acceptor connection.rs)
// oracle: mutant dropping the server RDP version between the Basic Settings Exchange and ConnectionResult
#[tokio::test]
async fn connection_result_reports_the_rdp_version_the_server_announced() {
    let (mut server, _display_tx) = hybrid_server();
    let handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut client, connection_result) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;

        assert_eq!(connection_result.server_rdp_version, gcc::RdpVersion::V5_PLUS);

        handle.quit("disconnect the client").unwrap();
        while client.read_pdu().await.is_ok() {}
        // A client closes its side once it has read the end of the stream, which ends the server's wait for it.
        drop(client);
        handle.quit("stop idle listener").unwrap();
        server_task.await.unwrap().unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("connection and shutdown must finish");
}

// oracle: mutant set_credential_list not queuing ServerEvent::SetCredentialList,
// or CredSSP checking only the first entry
#[tokio::test]
async fn server_handle_set_credential_list_accepts_any_listed_account() {
    let (mut server, _display_tx) = hybrid_server();
    let handle = server.handle().clone();
    handle
        .set_credential_list(vec![
            server::Credentials {
                username: "alice".to_owned(),
                password: "alice password".to_owned(),
                domain: None,
            },
            server::Credentials {
                username: "bob".to_owned(),
                password: "bob password".to_owned(),
                domain: None,
            },
        ])
        .unwrap();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut client, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(
                connector::Config {
                    credentials: connector::Credentials::UsernamePassword {
                        username: "bob".to_owned(),
                        password: "bob password".to_owned(),
                    },
                    ..hybrid_client_config()
                },
                client_addr,
            )
        })
        .await;

        handle.quit("disconnect authenticated client").unwrap();
        while client.read_pdu().await.is_ok() {}
        handle.quit("stop idle listener").unwrap();
        server_task.await.unwrap().unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("the second listed account must connect");
}

// oracle: mutant local_addr fabricating an address when none is bound
#[tokio::test]
async fn server_handle_local_addr_is_none_for_an_external_source() {
    let mut server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    let (mut source, _) = listener_source(false).await;
    let requests = async {
        assert_eq!(handle.local_addr().await.unwrap(), None);
        handle.quit("no internal listener").unwrap();
    };

    tokio::time::timeout(Duration::from_secs(2), async {
        let (result, ()) = tokio::join!(server.serve(&mut source), requests);
        result.unwrap();
    })
    .await
    .expect("external source must still service control requests");
}

// oracle: mutant quit or set_credentials reporting success after the server is dropped
#[tokio::test]
async fn server_handle_requests_fail_after_server_is_dropped() {
    let server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    drop(server);

    assert!(handle.quit("server dropped").is_err());
    assert!(
        handle
            .set_credentials(server::Credentials {
                username: "alice".to_owned(),
                password: "password".to_owned(),
                domain: None,
            })
            .is_err()
    );
    assert!(handle.local_addr().await.is_err());
}

// oracle: mutant local_addr reporting None for a dropped reply
#[tokio::test]
async fn server_handle_local_addr_fails_if_the_queued_request_is_dropped() {
    let server = server_for_handle_tests(None);
    let handle = server.handle().clone();
    let mut query = Box::pin(handle.local_addr());
    let mut context = Context::from_waker(Waker::noop());
    assert!(query.as_mut().poll(&mut context).is_pending());
    drop(server);

    assert!(query.await.is_err());
}

fn server_for_handle_tests(connection_handler: Option<Box<dyn server::ConnectionHandler>>) -> RdpServer {
    RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .with_connection_handler(connection_handler)
        .build()
}

#[tokio::test]
async fn test_client_server() {
    client_server(
        default_client_config(),
        |stage, _activation_factory, framed, _display_tx| async { (stage, framed) },
    )
    .await
}

/// Configuring UDP multitransport on the server must not disturb a client
/// that never advertises support for it: `set_multitransport_offer` gates on
/// the client's own GCC `MultiTransportChannelData` reciprocating, so with
/// `multitransport_flags: None` (the default) the acceptor never sends the
/// Initiate Multitransport Request and the connection proceeds exactly as it
/// does with no UDP transport configured at all.
#[tokio::test]
async fn test_client_server_with_udp_transport_configured_but_unused() {
    client_server_with_connector(
        default_client_config(),
        Vec::new(),
        Some(([127, 0, 0, 1], 0).into()),
        |connector| connector,
        |stage, _activation_factory, framed, _display_tx, _echo_handle| async { (stage, framed) },
    )
    .await;
}

/// Advertising the Graphics Pipeline early-capability bit must not disturb connection establishment.
///
/// The core testsuite separately decodes the emitted Connect Initial PDU and verifies the capability flag.
#[tokio::test]
async fn test_client_server_advertising_dyn_vc_gfx_protocol() {
    client_server(
        connector::Config {
            support_dyn_vc_gfx_protocol: true,
            ..default_client_config()
        },
        |stage, _activation_factory, framed, _display_tx| async { (stage, framed) },
    )
    .await
}

/// A server with a graphics pipeline factory advertises the pipeline in its RDP Negotiation Response, also to a
/// connection that negotiates while a session is live.
///
/// [MS-RDPBCGR] 2.2.1.2.1 RDP Negotiation Response (RDP_NEG_RSP): `DYNVC_GFX_PROTOCOL_SUPPORTED` means the server
/// supports the Graphics Pipeline Extension.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b2975bdc-6d56-49ee-9c57-f2ff3a0b6817
// oracle: spec MS-RDPBCGR §2.2.1.2.1 (the server supports the Graphics Pipeline Extension)
// oracle: reference FreeRDP/FreeRDP@65c0333c8191:libfreerdp/core/nego.c (set when the server supports the pipeline)
#[tokio::test]
async fn a_server_with_a_graphics_pipeline_advertises_it_when_negotiating() {
    let (idle, during_a_session) = negotiation_response_flags_idle_and_during_a_session(true).await;
    assert!(idle.contains(pdu::nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
    assert!(during_a_session.contains(pdu::nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
}

/// A server without a graphics pipeline factory doesn't claim to support the pipeline.
// oracle: spec MS-RDPBCGR §2.2.1.2.1 (the flag claims support for the Graphics Pipeline Extension)
#[tokio::test]
async fn a_server_without_a_graphics_pipeline_does_not_advertise_one() {
    let (idle, during_a_session) = negotiation_response_flags_idle_and_during_a_session(false).await;
    assert!(!idle.contains(pdu::nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
    assert!(!during_a_session.contains(pdu::nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
}

/// The flags of the RDP Negotiation Response a `Preempt` server sends to a connection while it's idle, and to one that
/// arrives during a session and so negotiates alongside it.
async fn negotiation_response_flags_idle_and_during_a_session(
    with_graphics_pipeline: bool,
) -> (pdu::nego::ResponseFlags, pdu::nego::ResponseFlags) {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (caps_tx, _caps_rx) = mpsc::unbounded_channel();
    let gfx_factory: Option<Box<dyn GfxServerFactory>> = if with_graphics_pipeline {
        Some(Box::new(TestGfxFactory { caps_tx }))
    } else {
        None
    };
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .with_gfx_factory(gfx_factory)
        .with_connection_policy(server::ConnectionPolicy::Preempt)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;

        let idle = negotiation_response_flags(server_addr).await;
        let (session, _) = connect_client(server_addr, |client_addr| {
            connector::ClientConnector::new(default_client_config(), client_addr)
        })
        .await;
        let during_a_session = negotiation_response_flags(server_addr).await;

        drop(session);
        server_task.abort();
        (idle, during_a_session)
    }));
    tokio::time::timeout(Duration::from_secs(20), test)
        .await
        .expect("both negotiations must finish")
}

/// Send `server_addr` a Connection Request for TLS and return the flags of the RDP Negotiation Response.
async fn negotiation_response_flags(server_addr: SocketAddr) -> pdu::nego::ResponseFlags {
    let stream = TcpStream::connect(server_addr).await.expect("connect to the server");
    let mut framed = ironrdp_tokio::TokioFramed::new(stream);
    let request = pdu::nego::ConnectionRequest {
        nego_data: None,
        flags: pdu::nego::RequestFlags::empty(),
        protocol: pdu::nego::SecurityProtocol::SSL,
        correlation_info: None,
    };
    let request = encode_vec(&X224(request)).expect("encode connection request");
    framed.write_all(&request).await.expect("send connection request");
    let (_, confirm) = framed.read_pdu().await.expect("read connection confirm");
    let confirm = decode::<X224<pdu::nego::ConnectionConfirm>>(&confirm)
        .expect("decode connection confirm")
        .0;
    let response = match confirm {
        pdu::nego::ConnectionConfirm::Response { flags, .. } => Ok(flags),
        pdu::nego::ConnectionConfirm::Failure { code } => Err(code),
    };
    response.expect("the server must accept the negotiation")
}

/// The server sizes fast-path updates by the client's Multifragment Update Capability Set.
///
/// [MS-RDPBCGR] 2.2.7.2.6: MaxRequestSize is the size of the client's reassembly buffer, so no
/// fragmented update may be larger. The IronRDP client echoes the size the server advertises,
/// so the test lowers it in the client's Confirm Active PDU on its way to the server, which
/// keeps advertising its default of 8 MB.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/01717954-716a-424d-af35-28fb2b86df89
// oracle: spec MS-RDPBCGR §2.2.7.2.6 (MaxRequestSize is the size of the client's reassembly buffer)
#[tokio::test]
async fn fast_path_updates_fit_the_client_max_request_size() {
    let largest = largest_fast_path_update(65_536).await;
    assert!(
        largest <= 65_536,
        "a {largest}-byte update exceeds the client's 65,536-byte MaxRequestSize"
    );
}

/// A client buffer smaller than one fast-path fragment gets updates of one fragment each.
///
/// [MS-RDPBCGR] 2.2.9.1.2.1: an update sent as a single fragment is never reassembled, so the
/// client's buffer does not bound it.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a1c4caa8-00ed-45bb-a06e-5177473766d3
// oracle: spec MS-RDPBCGR §2.2.9.1.2.1 (an update sent as a single FASTPATH_FRAGMENT_SINGLE is never reassembled)
#[tokio::test]
async fn a_client_max_request_size_below_one_fragment_gets_single_fragments() {
    let largest = largest_fast_path_update(4_096).await;
    assert!(
        4_096 < largest && largest <= MAX_FASTPATH_UPDATE_SIZE,
        "the largest update has {largest} bytes, not up to one {MAX_FASTPATH_UPDATE_SIZE}-byte fragment"
    );
}

/// Connects a client that advertises `client_max_request_size`, sends it one full frame, and
/// returns the size of the largest fast-path update the client reassembles.
async fn largest_fast_path_update(client_max_request_size: u32) -> usize {
    // The server's default, which it advertises in its Demand Active PDU.
    const SERVER_MAX_REQUEST_SIZE: u32 = 8 * 1024 * 1024;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();
    let rewritten = Arc::new(AtomicBool::new(false));
    let client_rewritten = Arc::clone(&rewritten);

    let local = tokio::task::LocalSet::new();
    let largest = local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move { server.run().await.unwrap() });

            let client = tokio::task::spawn_local({
                let rewritten = client_rewritten;
                async move {
                    let server_addr = local_addr_of(&ev).await;
                    let (mut framed, connection_result) = connect_client_with(
                        server_addr,
                        |client_addr| connector::ClientConnector::new(default_client_config(), client_addr),
                        |stream| MaxRequestSizeRewrite {
                            inner: stream,
                            from: multifragment_update_capability(SERVER_MAX_REQUEST_SIZE),
                            to: multifragment_update_capability(client_max_request_size),
                            rewritten,
                        },
                    )
                    .await
                    .expect("finalize connection");
                    let mut stage = ActiveStageBuilder {
                        static_channels: connection_result.static_channels,
                        user_channel_id: connection_result.user_channel_id,
                        io_channel_id: connection_result.io_channel_id,
                        message_channel_id: connection_result.message_channel_id,
                        share_id: connection_result.share_id,
                        compression_type: connection_result.compression_type,
                        enable_server_pointer: connection_result.enable_server_pointer,
                        pointer_software_rendering: connection_result.pointer_software_rendering,
                    }
                    .build();

                    display_tx
                        .send(DisplayUpdate::Bitmap(incompressible_frame(
                            DESKTOP_WIDTH,
                            DESKTOP_HEIGHT,
                        )))
                        .unwrap();

                    let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
                    let mut painted = 0;
                    let mut reassembled = 0;
                    let mut largest = 0;
                    while painted < usize::from(DESKTOP_WIDTH) * usize::from(DESKTOP_HEIGHT) {
                        let (action, payload) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                            .await
                            .expect("the whole frame arrives")
                            .expect("valid PDU");
                        if action == pdu::Action::FastPath {
                            let mut cursor = ReadCursor::new(&payload);
                            let _: FastPathHeader = decode_cursor(&mut cursor).expect("fast-path header");
                            let update: FastPathUpdatePdu<'_> = decode_cursor(&mut cursor).expect("fast-path update");
                            reassembled = match update.fragmentation {
                                Fragmentation::Single | Fragmentation::First => update.data.len(),
                                Fragmentation::Next | Fragmentation::Last => reassembled + update.data.len(),
                            };
                            largest = largest.max(reassembled);
                        }
                        for output in stage
                            .process(&mut image, action, &payload, None)
                            .expect("stage process")
                        {
                            match output {
                                ActiveStageOutput::GraphicsUpdate(rect) => {
                                    painted += usize::from(rect.width()) * usize::from(rect.height())
                                }
                                ActiveStageOutput::ResponseFrame(frame) => {
                                    framed.write_all(&frame).await.expect("write frame")
                                }
                                _ => {}
                            }
                        }
                    }

                    for output in stage.graceful_shutdown().expect("shutdown") {
                        if let ActiveStageOutput::ResponseFrame(frame) = output {
                            framed.write_all(&frame).await.expect("write frame");
                        }
                    }
                    while framed.read_pdu().await.is_ok() {}
                    let _ = ev.send(ServerEvent::Quit("bye".into()));
                    largest
                }
            });

            let ((), largest) = tokio::try_join!(server, client).expect("join");
            largest
        })
        .await;

    assert!(
        rewritten.load(Ordering::Relaxed),
        "the client's Multifragment Update Capability Set was not rewritten"
    );
    largest
}

/// A Multifragment Update Capability Set ([MS-RDPBCGR] 2.2.7.2.6) as it is encoded.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/01717954-716a-424d-af35-28fb2b86df89
fn multifragment_update_capability(max_request_size: u32) -> [u8; 8] {
    let mut capability = [0x1a, 0x00, 0x08, 0x00, 0, 0, 0, 0];
    capability[4..].copy_from_slice(&max_request_size.to_le_bytes());
    capability
}

/// Replaces the client's first Multifragment Update Capability Set before TLS encrypts it.
struct MaxRequestSizeRewrite<S> {
    inner: S,
    from: [u8; 8],
    to: [u8; 8],
    rewritten: Arc<AtomicBool>,
}

impl<S: AsyncRead + Unpin> AsyncRead for MaxRequestSizeRewrite<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MaxRequestSizeRewrite<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let at = (!this.rewritten.load(Ordering::Relaxed))
            .then(|| buf.windows(this.from.len()).position(|window| window == this.from))
            .flatten();
        let Some(at) = at else {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        };
        let mut patched = buf.to_vec();
        patched[at..at + this.to.len()].copy_from_slice(&this.to);
        let written = Pin::new(&mut this.inner).poll_write(cx, &patched);
        if let Poll::Ready(Ok(written)) = written
            && at + this.to.len() <= written
        {
            this.rewritten.store(true, Ordering::Relaxed);
        }
        written
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Advertises heartbeat support in the client's GCC data before TLS encryption.
struct HeartbeatCapabilityRewrite<S> {
    inner: S,
    rewritten: Arc<AtomicBool>,
    replacement: Option<(Vec<u8>, usize)>,
}

impl<S: AsyncRead + Unpin> AsyncRead for HeartbeatCapabilityRewrite<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HeartbeatCapabilityRewrite<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.replacement.is_none() && !this.rewritten.load(Ordering::Relaxed) {
            this.replacement = rewrite_heartbeat_capability(buf).map(|replacement| (replacement, 0));
        }
        let Some((replacement, offset)) = this.replacement.as_mut() else {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        };
        let end = (*offset + buf.len()).min(replacement.len());
        let written = Pin::new(&mut this.inner).poll_write(cx, &replacement[*offset..end]);
        if let Poll::Ready(Ok(written)) = written {
            *offset += written;
            if *offset == replacement.len() {
                this.rewritten.store(true, Ordering::Relaxed);
                this.replacement = None;
            }
        }
        written
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn rewrite_heartbeat_capability(buf: &[u8]) -> Option<Vec<u8>> {
    let packet = decode::<X224<X224Data<'_>>>(buf).ok()?;
    let mut initial = decode::<pdu::mcs::ConnectInitial>(&packet.0.data).ok()?;
    let mut blocks = initial.conference_create_request.into_gcc_blocks();
    blocks
        .core
        .optional_data
        .early_capability_flags
        .as_mut()?
        .insert(gcc::ClientEarlyCapabilityFlags::SUPPORT_HEART_BEAT_PDU);
    initial.conference_create_request = gcc::ConferenceCreateRequest::new(blocks).expect("GCC blocks");
    let data = encode_vec(&initial).expect("encode connect initial");
    let replacement = encode_vec(&X224(X224Data { data: data.into() })).expect("encode X.224 data");
    assert_eq!(replacement.len(), buf.len());
    Some(replacement)
}

// The IronRDP client sets NO_BITMAP_COMPRESSION_HDR in its General Capability Set.
// oracle: spec MS-RDPBCGR §2.2.7.1.1 and §2.2.9.1.1.3.1.2.2 (bitmapComprHdr is absent when the flag is set)
// oracle: mutant RdpServer not telling its encoder what the client's General Capability Set says
#[tokio::test]
async fn a_client_that_takes_bitmaps_without_the_compression_header_gets_them_without_it() {
    client_server(
        default_client_config(),
        |mut stage, _, mut framed, display_tx| async move {
            // Small enough to arrive as one fast-path update.
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(32, 32)))
                .unwrap();

            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            loop {
                let (action, payload) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                    .await
                    .expect("the bitmap update arrives")
                    .expect("valid PDU");
                for output in stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process")
                {
                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                        framed.write_all(&frame).await.expect("write frame");
                    }
                }
                if action != pdu::Action::FastPath {
                    continue;
                }
                let mut cursor = ReadCursor::new(&payload);
                let _: FastPathHeader = decode_cursor(&mut cursor).expect("fast-path header");
                let update: FastPathUpdatePdu<'_> = decode_cursor(&mut cursor).expect("fast-path update");
                if update.update_code != UpdateCode::Bitmap {
                    continue;
                }
                assert_eq!(update.fragmentation, Fragmentation::Single);
                assert!(update.compression_flags.is_none());
                let bitmaps: BitmapUpdateData<'_> = decode(update.data).expect("bitmap update data");
                for bitmap in &bitmaps.rectangles {
                    assert_eq!(
                        bitmap.compression_flags,
                        Compression::BITMAP_COMPRESSION | Compression::NO_BITMAP_COMPRESSION_HDR
                    );
                }
                break;
            }

            (stage, framed)
        },
    )
    .await;
}

/// A frame of pixels with no runs or repeats for an encoder to exploit.
fn incompressible_frame(width: u16, height: u16) -> server::BitmapUpdate {
    let len = usize::from(width) * usize::from(height) * 4;
    // xorshift64
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let data: Vec<u8> = core::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()[0]
    })
    .take(len)
    .collect();
    server::BitmapUpdate {
        x: 0,
        y: 0,
        width: NonZeroU16::new(width).unwrap(),
        height: NonZeroU16::new(height).unwrap(),
        format: PixelFormat::BgrA32,
        data: data.into(),
        stride: NonZeroUsize::new(usize::from(width) * 4).unwrap(),
    }
}

const DESKTOP_AREA: InclusiveRectangle = InclusiveRectangle {
    left: 0,
    top: 0,
    right: DESKTOP_WIDTH - 1,
    bottom: DESKTOP_HEIGHT - 1,
};

/// A client that lost part of what it shows asks for it with a Refresh Rect PDU, and gets it from the last frame.
///
/// [MS-RDPBCGR] 2.2.11.2 gives the case: "The client can use it to repaint sections of the client window that were
/// obscured by local applications."
/// [MS-RDPBCGR] 3.3.5.11.1 gives the answer: "Once this PDU has been processed, the server MUST send updated graphics
/// data for the region specified by the PDU."
/// The display sent a single frame, so what the server sends after the PDU must draw each pixel of the areas as that
/// frame did.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
// oracle: spec MS-RDPBCGR §3.3.5.11.1 (the server MUST send updated graphics data for the region specified by the PDU)
#[tokio::test]
async fn a_refresh_rect_has_each_area_drawn_again() {
    // One area crosses tile edges, and the other runs past the desktop's corner, so only part of it is on the desktop.
    let areas = [
        InclusiveRectangle {
            left: 40,
            top: 30,
            right: 139,
            bottom: 109,
        },
        InclusiveRectangle {
            left: DESKTOP_WIDTH - 80,
            top: DESKTOP_HEIGHT - 50,
            right: DESKTOP_WIDTH + 20,
            bottom: DESKTOP_HEIGHT + 10,
        },
    ];
    let on_desktop: Vec<InclusiveRectangle> = areas.iter().filter_map(|area| area.intersect(&DESKTOP_AREA)).collect();
    client_server(
        default_client_config(),
        move |mut stage, _, mut framed, display_tx| async move {
            let mut shown = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut shown, &[DESKTOP_AREA]).await;

            write_refresh_rect(&stage, &mut framed, &areas).await;
            let mut redrawn = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            draw_until_covered(&mut stage, &mut framed, &mut redrawn, &on_desktop).await;

            for area in &on_desktop {
                for y in area.top..=area.bottom {
                    let row = InclusiveRectangle {
                        top: y,
                        bottom: y,
                        ..area.clone()
                    };
                    assert!(
                        redrawn.data_for_rect(&row) == shown.data_for_rect(&row),
                        "row {y} of {area:?} isn't drawn as the frame drew it"
                    );
                }
            }
            (stage, framed)
        },
    )
    .await;
}

/// A Refresh Rect PDU naming the whole desktop as often as it can is answered with one redraw of the desktop.
///
/// The PDU counts its areas in one byte ([MS-RDPBCGR] [2.2.11.2.1]), so it can name 255.
/// A small area in a second PDU marks where the answer to the first ends, since the server takes the PDUs in order.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
/// [2.2.11.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/fe04a39d-dc10-489f-bea7-08dad5538547
#[tokio::test]
async fn a_refresh_rect_of_many_areas_has_the_desktop_drawn_once() {
    // Off the 64 pixel tile grid, so no tile of the first answer can pass for it.
    let marker = InclusiveRectangle {
        left: 68,
        top: 68,
        right: 119,
        bottom: 119,
    };
    client_server(
        default_client_config(),
        move |mut stage, _, mut framed, display_tx| async move {
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;

            write_refresh_rect(&stage, &mut framed, &[DESKTOP_AREA; 255]).await;
            write_refresh_rect(&stage, &mut framed, core::slice::from_ref(&marker)).await;
            let mut drawn = 0;
            'answered: loop {
                let (action, payload) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                    .await
                    .expect("the server answers both PDUs")
                    .expect("read PDU");
                for output in stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process")
                {
                    if let ActiveStageOutput::ResponseFrame(frame) = &output {
                        framed.write_all(frame).await.expect("write response frame");
                    }
                    let ActiveStageOutput::GraphicsUpdate(region) = output else {
                        continue;
                    };
                    if region == marker {
                        break 'answered;
                    }
                    drawn += usize::from(region.width()) * usize::from(region.height());
                }
            }

            let desktop = usize::from(DESKTOP_WIDTH) * usize::from(DESKTOP_HEIGHT);
            // oracle: spec MS-RDPBCGR §3.3.5.11.1 (updated graphics data for the region specified by the PDU)
            assert!(
                desktop <= drawn,
                "the answer drew {drawn} pixels, fewer than the desktop's {desktop}"
            );
            // oracle: mutant one redraw per area instead of one around them all
            assert!(
                drawn <= desktop,
                "the answer drew {drawn} pixels, more than the desktop's {desktop}"
            );
            (stage, framed)
        },
    )
    .await;
}

/// With the redraw pacing on, Refresh Rect PDUs sent back to back are answered with one redraw at once and one for all
/// the others, not one each.
/// Two redraws is the least: A loaded runner that pauses between writes for longer than the redraw interval may split
/// the others further, but only a pause after every write would give each request its own redraw.
// oracle: mutant answering each Refresh Rect PDU with its own redraw, or a server that leaves out the interval
// `enable_redraw_pacing` set
#[tokio::test]
async fn refresh_rects_in_a_burst_are_joined_into_few_redraws() {
    const BURST: usize = 20;
    let tile = InclusiveRectangle {
        left: 0,
        top: 0,
        right: 63,
        bottom: 63,
    };
    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: true,
        },
        None,
        default_client_config(),
        Vec::new(),
        TestServerOptions {
            redraw_interval: Some(server::DEFAULT_REDRAW_INTERVAL),
            ..Default::default()
        },
        |connector| connector,
        move |mut stage, _, mut framed, display_tx, _| async move {
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;

            for _ in 0..BURST {
                write_refresh_rect(&stage, &mut framed, core::slice::from_ref(&tile)).await;
            }
            // The server sends nothing else meanwhile, so two quiet seconds end the answers.
            let mut drawn = 0;
            while let Ok(frame) = tokio::time::timeout(Duration::from_secs(2), framed.read_pdu()).await {
                let (action, payload) = frame.expect("read PDU");
                for output in stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process")
                {
                    if let ActiveStageOutput::ResponseFrame(frame) = &output {
                        framed.write_all(frame).await.expect("write response frame");
                    }
                    if let ActiveStageOutput::GraphicsUpdate(region) = output {
                        drawn += region
                            .intersect(&tile)
                            .map_or(0, |part| usize::from(part.width()) * usize::from(part.height()));
                    }
                }
            }

            let redraws = drawn / (usize::from(tile.width()) * usize::from(tile.height()));
            assert!(
                (2..BURST).contains(&redraws),
                "the burst of {BURST} is answered with 2 to {} redraws of the area, not {redraws}",
                BURST - 1
            );
            (stage, framed)
        },
    )
    .await;
}

/// Before the display has sent a whole frame, the server has no desktop to redraw from, so it sends nothing itself and
/// asks the display.
// oracle: mutant the server taking a smaller update for the desktop it redraws from, or dropping the request
#[tokio::test]
async fn a_refresh_rect_before_any_whole_frame_goes_to_the_display() {
    const SIDE: u16 = 128;
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let asked_in_test = Arc::clone(&asked);
    client_server_with_display(
        move |rx| RedrawRecorder {
            display: TestDisplay {
                rx,
                offers_display_control: true,
            },
            areas: asked,
        },
        None,
        default_client_config(),
        Vec::new(),
        TestServerOptions::default(),
        |connector| connector,
        move |mut stage, _, mut framed, display_tx, _| async move {
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(SIDE, SIDE)))
                .unwrap();
            let drawn = InclusiveRectangle {
                left: 0,
                top: 0,
                right: SIDE - 1,
                bottom: SIDE - 1,
            };
            draw_until_covered(&mut stage, &mut framed, &mut image, &[drawn]).await;

            write_refresh_rect(&stage, &mut framed, &[DESKTOP_AREA]).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while asked_in_test.lock().unwrap().is_empty() {
                assert!(Instant::now() < deadline, "the display was not asked to redraw");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !serve_one_pdu(&mut stage, &mut framed, &mut image).await,
                "the server answered with no whole frame to redraw from"
            );
            assert_eq!(*asked_in_test.lock().unwrap(), [DESKTOP_AREA]);
            (stage, framed)
        },
    )
    .await;
}

/// While graphics pipeline surfaces draw the screen, a Refresh Rect PDU goes to the display, and the server sends the
/// whole frame it answers with, though it's the one sent before.
/// After the surfaces are gone the server asks again, sends that frame again, and then redraws from it.
///
/// [MS-RDPBCGR] 3.3.5.11.1 says "the server MUST send updated graphics data for the region specified by the PDU".
/// The server keeps none of what the surfaces show, so only the display has that data, and the server's copy of the
/// earlier bitmap updates is out of date until a whole frame replaces it.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
// oracle: spec MS-RDPBCGR §3.3.5.11.1 (the display, which has the surfaces' pixels, is asked for the region)
// oracle: mutant the server answers from its copy while surfaces draw the screen, or after they are gone
// oracle: mutant the server compares the frame sent again with its outdated copy, or leaves it marked outdated
#[tokio::test]
async fn a_refresh_rect_over_the_graphics_pipeline_goes_to_the_display() {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let handles = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let asked_in_test = Arc::clone(&asked);
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(RedrawRecorder {
            display: TestDisplay {
                rx: Arc::new(Mutex::new(display_rx)),
                offers_display_control: true,
            },
            areas: Arc::clone(&asked),
        })
        .with_gfx_factory(Some(Box::new(WindowGfxFactory {
            handles: Arc::clone(&handles),
        })))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();
    let client_config = connector::Config {
        support_dyn_vc_gfx_protocol: true,
        ..default_client_config()
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(Box::pin(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let (mut framed, connection_result) = connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(client_config, client_addr)
                    .with_static_channel(DrdynvcClient::new().with_dynamic_channel(TestEgfxClient::default()))
            })
            .await;
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            // The pipeline is ready once it has the capabilities the client sends when the server creates the channel.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !handles
                .lock()
                .unwrap()
                .last()
                .is_some_and(|pipeline| pipeline.lock().unwrap().is_ready())
            {
                assert!(Instant::now() < deadline, "the graphics pipeline did not get ready");
                serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            }

            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;
            let pipeline = Arc::clone(handles.lock().unwrap().last().expect("an EGFX pipeline"));
            let channel_id = pipeline.lock().unwrap().channel_id().expect("an EGFX channel");
            let (surface, queued) = {
                let mut pipeline = pipeline.lock().unwrap();
                let surface = pipeline
                    .create_surface(DESKTOP_WIDTH, DESKTOP_HEIGHT)
                    .expect("create a surface");
                assert!(pipeline.map_surface_to_output(surface, 0, 0));
                (surface, pipeline.drain_output())
            };
            send_pipeline_output(&ev, channel_id, queued);
            // The server has taken the event once its messages arrive.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !serve_one_pdu(&mut stage, &mut framed, &mut image).await {
                assert!(Instant::now() < deadline, "the pipeline messages did not arrive");
            }

            // By the second request a whole frame has replaced the server's copy, and the display is still asked.
            for requests in 1..=2 {
                write_refresh_rect(&stage, &mut framed, &[DESKTOP_AREA]).await;
                let deadline = Instant::now() + Duration::from_secs(10);
                while asked_in_test.lock().unwrap().len() < requests {
                    assert!(Instant::now() < deadline, "the display was not asked to redraw");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                display_tx
                    .send(DisplayUpdate::Bitmap(incompressible_frame(
                        DESKTOP_WIDTH,
                        DESKTOP_HEIGHT,
                    )))
                    .unwrap();
                draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;
            }

            let queued = {
                let mut pipeline = pipeline.lock().unwrap();
                assert!(pipeline.delete_surface(surface));
                pipeline.drain_output()
            };
            send_pipeline_output(&ev, channel_id, queued);
            // The server has taken the event once its messages arrive.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !serve_one_pdu(&mut stage, &mut framed, &mut image).await {
                assert!(Instant::now() < deadline, "the pipeline messages did not arrive");
            }

            write_refresh_rect(&stage, &mut framed, &[DESKTOP_AREA]).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while asked_in_test.lock().unwrap().len() < 3 {
                assert!(Instant::now() < deadline, "the display was not asked to redraw again");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Pipeline messages may still be queued, so only a graphics update would be an answer from the copy.
            while let Ok(Ok((action, payload))) =
                tokio::time::timeout(Duration::from_millis(150), framed.read_pdu()).await
            {
                for output in stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process")
                {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                        ActiveStageOutput::GraphicsUpdate(_) => panic!("the server answered from an outdated copy"),
                        _ => {}
                    }
                }
            }

            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;
            write_refresh_rect(&stage, &mut framed, &[DESKTOP_AREA]).await;
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;

            drop(framed);
            server_task.abort();
        }))
        .await;

    // Two requests came while a surface existed, and the third while the server's copy was out of date.
    assert_eq!(*asked.lock().unwrap(), [DESKTOP_AREA, DESKTOP_AREA, DESKTOP_AREA]);
}

/// A client that stopped display updates and resumes them has the desktop sent again, from the last frame.
///
/// [MS-RDPBCGR] 3.3.5.11.2 says "the server MUST stop or resume sending graphics updates", and says nothing of drawing
/// the desktop again, so that's the server's choice.
/// The IronRDP client asks for a whole redraw by sending this pair of PDUs.
/// Product behavior note 38 of [MS-RDPBCGR] 2.2.11.2 gives the pair as the workaround for Refresh Rect on Microsoft
/// servers.
/// The display sent a single frame, so what the server sends after the resume must draw each pixel as that frame did.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
// oracle: mutant the server resuming display updates without drawing the desktop again (MS-RDPBCGR 2.2.11.2 product
// behavior note 38 gives a Suppress Output PDU that suppresses display updates, followed by one that resumes them, as
// the way to force a refresh of the entire virtual desktop on Microsoft RDP 8.0 and 8.1 servers, but no sentence
// requires the redraw)
#[tokio::test]
async fn resuming_display_updates_has_the_desktop_drawn_again() {
    client_server(
        default_client_config(),
        move |mut stage, _, mut framed, display_tx| async move {
            let mut shown = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut shown, &[DESKTOP_AREA]).await;

            write_suppress_output(&stage, &mut framed, None).await;
            write_suppress_output(&stage, &mut framed, Some((DESKTOP_WIDTH, DESKTOP_HEIGHT))).await;
            let mut redrawn = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            draw_until_covered(&mut stage, &mut framed, &mut redrawn, &[DESKTOP_AREA]).await;

            assert!(
                redrawn.data_for_rect(&DESKTOP_AREA) == shown.data_for_rect(&DESKTOP_AREA),
                "the desktop isn't drawn as the frame drew it"
            );
            (stage, framed)
        },
    )
    .await;
}

/// While graphics pipeline surfaces draw the screen, the server keeps none of their pixels, so when a client resumes
/// display updates it asks the display for the desktop instead of drawing its copy of the earlier bitmap updates.
// oracle: mutant the server resuming display updates without asking the display while a surface exists
// oracle: mutant the server answering a resume from its copy while surfaces draw the screen
#[tokio::test]
async fn resuming_display_updates_over_the_graphics_pipeline_goes_to_the_display() {
    let handles = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let asked_in_display = Arc::clone(&asked);
    let asked_in_client = Arc::clone(&asked);
    let handles_in_factory = Arc::clone(&handles);
    client_server_with_display(
        move |rx| RedrawRecorder {
            display: TestDisplay {
                rx,
                offers_display_control: true,
            },
            areas: asked_in_display,
        },
        None,
        connector::Config {
            support_dyn_vc_gfx_protocol: true,
            ..default_client_config()
        },
        Vec::new(),
        TestServerOptions {
            gfx_factory: Some(Box::new(WindowGfxFactory {
                handles: handles_in_factory,
            })),
            ..Default::default()
        },
        |connector| connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(TestEgfxClient::default())),
        move |mut stage, _, mut framed, display_tx, _| async move {
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            // The pipeline is ready once it has the capabilities the client sends when the server creates the channel.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !handles
                .lock()
                .unwrap()
                .last()
                .is_some_and(|pipeline| pipeline.lock().unwrap().is_ready())
            {
                assert!(Instant::now() < deadline, "the graphics pipeline did not get ready");
                serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            }

            // The server has a whole frame to draw from, so only the surface sends it to the display.
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            draw_until_covered(&mut stage, &mut framed, &mut image, &[DESKTOP_AREA]).await;
            {
                let pipeline = Arc::clone(handles.lock().unwrap().last().expect("an EGFX pipeline"));
                let mut pipeline = pipeline.lock().unwrap();
                let surface = pipeline
                    .create_surface(DESKTOP_WIDTH, DESKTOP_HEIGHT)
                    .expect("create a surface");
                assert!(pipeline.map_surface_to_output(surface, 0, 0));
            }

            write_suppress_output(&stage, &mut framed, None).await;
            write_suppress_output(&stage, &mut framed, Some((DESKTOP_WIDTH, DESKTOP_HEIGHT))).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while asked_in_client.lock().unwrap().is_empty() {
                assert!(Instant::now() < deadline, "the display was not asked to redraw");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Pipeline messages may still be queued, so only a graphics update would be an answer from the copy.
            while let Ok(Ok((action, payload))) =
                tokio::time::timeout(Duration::from_millis(150), framed.read_pdu()).await
            {
                for output in stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process")
                {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                        ActiveStageOutput::GraphicsUpdate(_) => panic!("the server answered from its copy"),
                        _ => {}
                    }
                }
            }
            (stage, framed)
        },
    )
    .await;

    assert_eq!(*asked.lock().unwrap(), [DESKTOP_AREA]);
}

/// Sends what a graphics pipeline queued to the client, as an embedder does.
fn send_pipeline_output(ev: &UnboundedSender<ServerEvent>, channel_id: u32, queued: Vec<DvcMessage>) {
    let messages = ironrdp_dvc::encode_dvc_messages(channel_id, queued, ironrdp::svc::ChannelFlags::empty())
        .expect("encode graphics pipeline messages");
    ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
        messages,
    }))
    .unwrap();
}

/// Sends a Refresh Rect PDU asking for `areas`.
async fn write_refresh_rect(
    stage: &ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    areas: &[InclusiveRectangle],
) {
    let mut frame = pdu::WriteBuf::new();
    stage
        .encode_static(
            &mut frame,
            ShareDataPdu::RefreshRectangle(RefreshRectanglePdu {
                areas_to_refresh: areas.to_vec(),
            }),
        )
        .expect("encode Refresh Rect PDU");
    framed.write_all(frame.filled()).await.expect("write Refresh Rect PDU");
}

/// Sends a Suppress Output PDU that stops display updates, or resumes them for a desktop of `resume`'s size.
async fn write_suppress_output(
    stage: &ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    resume: Option<(u16, u16)>,
) {
    let frame = stage
        .encode_suppress_output(resume)
        .expect("encode Suppress Output PDU");
    framed.write_all(&frame).await.expect("write Suppress Output PDU");
}

/// Serves the client, decoding into `image`, until its graphics updates have drawn every pixel of `areas`.
///
/// Fails when no PDU comes for 10 seconds before that.
async fn draw_until_covered(
    stage: &mut ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    image: &mut DecodedImage,
    areas: &[InclusiveRectangle],
) {
    let mut undrawn: Vec<usize> = areas
        .iter()
        .map(|area| usize::from(area.width()) * usize::from(area.height()))
        .collect();
    while undrawn.iter().any(|pixels| *pixels != 0) {
        let (action, payload) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
            .await
            .expect("the server draws every area")
            .expect("read PDU");
        for output in stage.process(image, action, &payload, None).expect("stage process") {
            if let ActiveStageOutput::ResponseFrame(frame) = &output {
                framed.write_all(frame).await.expect("write response frame");
            }
            let ActiveStageOutput::GraphicsUpdate(region) = output else {
                continue;
            };
            for (area, pixels) in areas.iter().zip(&mut undrawn) {
                let drawn = region
                    .intersect(area)
                    .map_or(0, |drawn| usize::from(drawn.width()) * usize::from(drawn.height()));
                *pixels = pixels.saturating_sub(drawn);
            }
        }
    }
}

#[tokio::test]
async fn test_deactivation_reactivation() {
    let client_config = default_client_config();
    let mut image = DecodedImage::new(
        PixelFormat::RgbA32,
        client_config.desktop_size.width,
        client_config.desktop_size.height,
    );
    client_server(
        client_config,
        |mut stage, activation_factory, mut framed, display_tx| async move {
            display_tx
                .send(DisplayUpdate::Resize(DesktopSize {
                    width: 2048,
                    height: 2048,
                }))
                .unwrap();
            // The logon notification sent at activation may come first.
            loop {
                let (action, payload) = framed.read_pdu().await.expect("valid PDU");
                let outputs = stage
                    .process(&mut image, action, &payload, None)
                    .expect("stage process");
                if outputs
                    .iter()
                    .any(|output| matches!(output, ActiveStageOutput::DeactivateAll))
                {
                    run_reactivation(&mut stage, &activation_factory, &mut framed).await;
                    break;
                }
            }
            (stage, framed)
        },
    )
    .await
}

/// Executes the client side of the Deactivation-Reactivation Sequence, after the server's
/// Deactivate All PDU has been received:
/// <https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432>
async fn run_reactivation(
    stage: &mut ActiveStage,
    activation_factory: &connector::connection_activation::ConnectionActivationFactory,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
) {
    debug!("Received Server Deactivate All PDU, executing Deactivation-Reactivation Sequence");
    let mut connection_activation = activation_factory.create();
    let mut buf = pdu::WriteBuf::new();
    loop {
        let written = ironrdp_async::single_sequence_step_read(framed, &mut connection_activation, &mut buf)
            .await
            .map_err(|e| session::custom_err!("read deactivation-reactivation sequence step", e))
            .unwrap();

        if written.size().is_some() {
            framed
                .write_all(buf.filled())
                .await
                .map_err(|e| session::custom_err!("write deactivation-reactivation sequence step", e))
                .unwrap();
        }

        if let connector::connection_activation::ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
            static_channel_chunk_size,
            ..
        } = connection_activation.connection_activation_state()
        {
            debug!(?desktop_size, "Deactivation-Reactivation Sequence completed");
            // Update the active stage with the new channel IDs and pointer settings.
            assert!(stage.reactivate(
                connection_activation.io_channel_id(),
                connection_activation.user_channel_id(),
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ));
            return;
        }
    }
}

#[test]
fn test_reactivation_preserves_bulk_decompression_history() {
    let mut stage = ActiveStageBuilder {
        static_channels: StaticChannelSet::new(),
        user_channel_id: 1001,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: Some(PduCompressionType::K64),
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();

    let mut image = DecodedImage::new(PixelFormat::RgbA32, 4, 4);
    let mut compressor = BulkCompressor::new(BulkCompressionType::Rdp5);
    let (first_frame, first_flags) = compressed_bitmap_fastpath_frame(&mut compressor);
    assert_ne!(first_flags & bulk_flags::PACKET_COMPRESSED, 0);

    stage
        .process(&mut image, pdu::Action::FastPath, &first_frame, None)
        .expect("compressed FastPath update before reactivation");

    assert!(stage.reactivate(1003, 1001, 2, false, false, 1600));

    let (second_frame, second_flags) = compressed_bitmap_fastpath_frame(&mut compressor);
    assert_ne!(second_flags & bulk_flags::PACKET_COMPRESSED, 0);
    assert_eq!(
        second_flags & (bulk_flags::PACKET_FLUSHED | bulk_flags::PACKET_AT_FRONT),
        0
    );

    let outputs = stage
        .process(&mut image, pdu::Action::FastPath, &second_frame, None)
        .expect("compressed FastPath update referencing pre-reactivation history");

    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ActiveStageOutput::GraphicsUpdate(_)))
    );
}

fn compressed_bitmap_fastpath_frame(compressor: &mut BulkCompressor) -> (Vec<u8>, u32) {
    let bitmap = BitmapUpdateData {
        rectangles: vec![BitmapData {
            rectangle: InclusiveRectangle {
                left: 0,
                top: 0,
                right: 3,
                bottom: 3,
            },
            width: 4,
            height: 4,
            bits_per_pixel: 32,
            compression_flags: Compression::empty(),
            compressed_data_header: None,
            bitmap_data: &[0x40; 64],
        }],
    };
    let bitmap_data = encode_vec(&bitmap).expect("encode bitmap update");

    let (compressed_size, flags) = compressor.compress(&bitmap_data).expect("compress bitmap update");

    let compressed_data = compressor.compressed_data(compressed_size);
    let update = FastPathUpdatePdu {
        fragmentation: Fragmentation::Single,
        update_code: UpdateCode::Bitmap,
        compression_flags: Some(CompressionFlags::from_bits_retain(
            u8::try_from(flags & !bulk_flags::COMPRESSION_TYPE_MASK).expect("compression flags fit in u8"),
        )),
        compression_type: Some(PduCompressionType::K64),
        data: compressed_data,
    };
    let header = FastPathHeader::new(EncryptionFlags::empty(), update.size());

    let mut frame = encode_vec(&header).expect("encode FastPath header");
    frame.extend(encode_vec(&update).expect("encode FastPath update"));
    (frame, flags)
}

/// Reads one PDU from the server, waiting at most 150 ms, processes it and writes back whatever the client answers.
/// Returns whether a PDU arrived.
async fn serve_one_pdu(
    stage: &mut ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    image: &mut DecodedImage,
) -> bool {
    let read_result = tokio::time::timeout(Duration::from_millis(150), framed.read_pdu()).await;
    let Ok(Ok((action, frame))) = read_result else {
        return false;
    };

    let outputs = stage.process(image, action, &frame, None).expect("stage process");
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            framed.write_all(&frame).await.expect("write response frame");
        }
    }
    true
}

/// Sends echo requests and serves the client session until the server reports
/// the round trip for `payload`, or five seconds pass.
///
/// The server drops a request sent before the client has opened the ECHO channel, so a request sent then is sent
/// again as soon as the channel is open, instead of after the next 20 PDUs: with no PDUs to serve, those take three
/// of the five seconds.
async fn drive_echo_round_trip(
    stage: &mut ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    echo_handle: &server::EchoServerHandle,
    payload: &[u8],
) -> Option<server::EchoRoundTripMeasurement> {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        let sent_while_open = echo_handle.is_channel_open();
        echo_handle.send_request(payload.to_vec()).expect("send echo request");

        for _ in 0..20 {
            if let Some(measurement) = echo_handle
                .take_measurements()
                .into_iter()
                .find(|measurement| measurement.payload == payload)
            {
                return Some(measurement);
            }

            serve_one_pdu(stage, framed, &mut image).await;
            if !sent_while_open && echo_handle.is_channel_open() {
                break;
            }
        }
    }

    None
}

#[tokio::test]
async fn test_echo_virtual_channel_end_to_end() {
    let payload = b"ironrdp echo e2e".to_vec();
    let echo_payload = payload.clone();

    client_server_with_connector(
        default_client_config(),
        Vec::new(),
        None,
        |connector| connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(EchoClient::new())),
        move |mut stage, _activation_factory, mut framed, display_tx, echo_handle| async move {
            let _display_tx = display_tx;

            let measurement = drive_echo_round_trip(&mut stage, &mut framed, &echo_handle, &echo_payload)
                .await
                .expect("echo RTT measurement was not produced");
            assert_eq!(measurement.payload, echo_payload);
            // oracle: spec MS-RDPEDYC §2.2.2.2
            assert!(echo_handle.is_channel_open(), "the client accepted the ECHO channel");

            (stage, framed)
        },
    )
    .await
}

/// Client side of the redirected test device: what the URBDRC listener assigned, and the
/// transfer-in requests the device received, in arrival order.
#[derive(Default)]
struct UsbClientState {
    capability_exchanged: bool,
    control_channel: Option<u32>,
    device_channel: Option<u32>,
    transfer_in_requests: Vec<RequestId>,
}

type SharedUsbClientState = Arc<StdMutex<UsbClientState>>;

/// Hands the test device to the first device channel the server creates.
struct TestUsbDeviceManager {
    state: SharedUsbClientState,
    device: Option<Box<dyn UrbdrcDeviceBackend>>,
}

impl DeviceManagerBackend for TestUsbDeviceManager {
    fn control_channel_assigned(&mut self, channel_id: u32) {
        self.state.lock().unwrap().control_channel = Some(channel_id);
    }

    fn take_device_for_channel(&mut self, channel_id: u32) -> Option<Box<dyn UrbdrcDeviceBackend>> {
        self.state.lock().unwrap().device_channel = Some(channel_id);
        self.device.take()
    }
}

/// A device that leaves every request pending, so the test decides when each one completes.
struct TestUsbDevice(SharedUsbClientState);

impl UrbdrcDeviceBackend for TestUsbDevice {
    fn device_info(&mut self, _: u32) -> pdu::PduResult<DeviceInfo> {
        Ok(DeviceInfo {
            location: UsbDeviceLocation {
                bus_number: 1,
                address: 1,
                port_numbers: vec![1],
            },
            descriptor: UsbDeviceDescriptorInfo {
                vendor_id: 0x1234,
                product_id: 0x5678,
                device_version: 0x0100,
                usb_version: BcdVersion::from_raw(0x0200),
                class_codes: UsbClassCodes::PER_INTERFACE,
                num_configurations: 1,
            },
            active_config: None,
            speed: UsbConnectionSpeed::Full,
            isochronous: false,
        })
    }

    fn cancel_request(&mut self, _: RequestId, _: u32) {}

    fn query_device_text(&mut self, _: u32, _: u32, _: u32) -> pdu::PduResult<DeviceText> {
        Ok(DeviceText {
            hresult: 0,
            description: String::new(),
        })
    }

    fn io_control(
        &mut self,
        _: u32,
        _: RequestId,
        _: IoControlPacket,
    ) -> pdu::PduResult<Option<IoControlCompletionResult>> {
        Ok(None)
    }

    fn internal_io_control(
        &mut self,
        _: u32,
        _: RequestId,
        _: InternalIoControlPacket,
    ) -> pdu::PduResult<Option<IoControlCompletionResult>> {
        Ok(None)
    }

    fn transfer_in(
        &mut self,
        _: u32,
        request_id: RequestId,
        _: TransferInPacket,
    ) -> pdu::PduResult<Option<TransferInCompletionResult>> {
        self.0.lock().unwrap().transfer_in_requests.push(request_id);
        Ok(None)
    }

    fn transfer_out(
        &mut self,
        _: u32,
        _: RequestId,
        _: TransferOutPacket,
    ) -> pdu::PduResult<Option<TransferOutCompletionResult>> {
        Ok(None)
    }

    fn transfer_out_no_ack(&mut self, _: u32, _: RequestId, _: TransferOutPacket) -> pdu::PduResult<()> {
        Ok(())
    }

    fn retract(&mut self, _: u32) -> pdu::PduResult<()> {
        Ok(())
    }
}

/// Passes the handle of each device the client announces to the test.
struct TestUsbFactory(UnboundedSender<UsbDeviceHandle>);

impl DeviceFactory for TestUsbFactory {
    fn create_device(&mut self) -> Option<Box<dyn UsbRedirDevice>> {
        Some(Box::new(TestUsbServerDevice(self.0.clone())))
    }
}

struct TestUsbServerDevice(UnboundedSender<UsbDeviceHandle>);

impl UsbRedirDevice for TestUsbServerDevice {
    fn device_added(&mut self, info: RdpUsbDeviceAnnounceInfo) {
        self.0.send(info.usb_handle).unwrap();
    }

    fn device_text(&mut self, _: DeviceText) {}
}

/// Logs `label` when the completion it waits on wakes it.
struct WakeRecorder {
    label: &'static str,
    log: Arc<StdMutex<Vec<&'static str>>>,
    woken: Arc<tokio::sync::Notify>,
}

impl std::task::Wake for WakeRecorder {
    fn wake(self: Arc<Self>) {
        self.log.lock().unwrap().push(self.label);
        self.woken.notify_one();
    }
}

/// Serves the client session until `ready` yields a value, or five seconds pass.
async fn serve_until<T>(
    stage: &mut ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    mut ready: impl FnMut() -> Option<T>,
) -> T {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "the session did not reach the expected state"
        );
        serve_one_pdu(stage, framed, &mut image).await;
    }
}

/// Sends `messages` on the DRDYNVC channel `channel_id`.
async fn send_dvc_messages(
    stage: &ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    channel_id: u32,
    messages: Vec<DvcMessage>,
) {
    let messages = ironrdp_dvc::encode_dvc_messages(channel_id, messages, ironrdp::svc::ChannelFlags::empty())
        .expect("encode DVC messages");
    let frame = stage
        .process_svc_processor_messages(SvcProcessorMessages::<DrdynvcClient>::new(messages))
        .expect("frame DVC messages");
    framed.write_all(&frame).await.expect("write DVC messages");
}

fn usb_descriptor_request() -> GetDescriptorRequest {
    GetDescriptorRequest {
        recipient: Recipient::DEVICE,
        descriptor_type: descriptor_type::DEVICE,
        descriptor_index: 0,
        index: 0,
        requested_length: 18,
    }
}

/// A successful transfer-in completion returning `data`.
fn usb_transfer_in_completion(data: &[u8]) -> TransferInCompletionResult {
    TransferInCompletionResult {
        ts_urb_result: TsUrbResult {
            header: TsUrbResultHeader {
                usbd_status: 0, // USBD_STATUS_SUCCESS
            },
            payload: None,
        },
        hresult: 0, // S_OK
        output_buffer: data.to_vec(),
    }
}

fn usb_descriptor(completion: ServerResult<UsbRequestCompletion>) -> Vec<u8> {
    let Ok(UsbRequestCompletion::Descriptor(Ok(data))) = completion else {
        unreachable!("the completion is a successful descriptor: {completion:?}");
    };
    data
}

// oracle: reference crates/ironrdp-server/src/urbdrc.rs UsbDeviceHandle "Completion order" docs
// oracle: mutant USB completions of one device made ready out of the order the client sends them, held back behind
// requests submitted earlier, or delivered to another request.
#[tokio::test]
async fn usb_completions_become_ready_in_the_order_the_client_sends_them() {
    let state = SharedUsbClientState::default();
    let listener = UrbdrcListener::new(
        Box::new({
            let state = Arc::clone(&state);
            move || {
                state.lock().unwrap().capability_exchanged = true;
                Ok(Vec::new())
            }
        }),
        Box::new(TestUsbDeviceManager {
            state: Arc::clone(&state),
            device: Some(Box::new(TestUsbDevice(Arc::clone(&state)))),
        }),
    );
    let (handle_tx, mut handle_rx) = mpsc::unbounded_channel();

    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: true,
        },
        None,
        default_client_config(),
        Vec::new(),
        TestServerOptions {
            usb_factory: Some(Box::new(TestUsbFactory(handle_tx))),
            ..Default::default()
        },
        |connector| connector.with_static_channel(DrdynvcClient::new().with_listener(listener)),
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;

            let control_channel = serve_until(&mut stage, &mut framed, || {
                let state = state.lock().unwrap();
                state.capability_exchanged.then(|| state.control_channel.unwrap())
            })
            .await;
            let announcement = stage
                .get_svc_processor_mut::<DrdynvcClient>()
                .unwrap()
                .get_dvc_by_channel_id::<UrbdrcControlClient>(control_channel)
                .unwrap()
                .processor()
                .add_virtual_channel()
                .unwrap();
            send_dvc_messages(&stage, &mut framed, control_channel, vec![announcement]).await;
            let handle = serve_until(&mut stage, &mut framed, || handle_rx.try_recv().ok()).await;

            let mut first = handle.get_descriptor(usb_descriptor_request()).await.unwrap().wait();
            let mut second = handle.get_descriptor(usb_descriptor_request()).await.unwrap().wait();
            let (device_channel, first_id, second_id) = serve_until(&mut stage, &mut framed, || {
                let state = state.lock().unwrap();
                match *state.transfer_in_requests.as_slice() {
                    [first_id, second_id] => Some((state.device_channel.unwrap(), first_id, second_id)),
                    _ => None,
                }
            })
            .await;

            let log = Arc::new(StdMutex::new(Vec::new()));
            let woken = Arc::new(tokio::sync::Notify::new());
            for (future, label) in [(&mut first, "first"), (&mut second, "second")] {
                let waker = Waker::from(Arc::new(WakeRecorder {
                    label,
                    log: Arc::clone(&log),
                    woken: Arc::clone(&woken),
                }));
                assert!(Pin::new(future).poll(&mut Context::from_waker(&waker)).is_pending());
            }

            // Both completions travel in one write, so the server receives them back to back.
            let completions = {
                let drdynvc = stage.get_svc_processor_mut::<DrdynvcClient>().unwrap();
                let mut channel = drdynvc
                    .get_dvc_by_channel_id_mut::<UrbdrcDeviceClient>(device_channel)
                    .unwrap();
                let device = channel.processor_mut();
                vec![
                    device
                        .transfer_in_completion(second_id, usb_transfer_in_completion(b"second"))
                        .unwrap(),
                    device
                        .transfer_in_completion(first_id, usb_transfer_in_completion(b"first"))
                        .unwrap(),
                ]
            };
            send_dvc_messages(&stage, &mut framed, device_channel, completions).await;

            tokio::time::timeout(Duration::from_secs(5), async {
                while log.lock().unwrap().len() < 2 {
                    woken.notified().await;
                }
            })
            .await
            .expect("both completions became ready");
            assert_eq!(*log.lock().unwrap(), ["second", "first"]);
            assert_eq!(usb_descriptor(second.await), b"second");
            assert_eq!(usb_descriptor(first.await), b"first");

            (stage, framed)
        },
    )
    .await
}

// oracle: mutant `ironrdp-server` not passing its dynamic channel message limit to the DRDYNVC server, passing its
// static one instead, or bounding the DRDYNVC static channel by its static channel message limit, which ends the
// session.
#[tokio::test]
async fn the_server_closes_a_dynamic_channel_whose_message_exceeds_its_limit() {
    const LIMIT: usize = 32;

    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: true,
        },
        None,
        default_client_config(),
        Vec::new(),
        TestServerOptions {
            // Below the dynamic limit, which the DRDYNVC static channel must not take, nor the dynamic channels.
            max_static_channel_message_size: Some(LIMIT / 2),
            max_dynamic_channel_message_size: Some(LIMIT),
            ..Default::default()
        },
        |connector| connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(EchoClient::new())),
        move |mut stage, _activation_factory, mut framed, display_tx, echo_handle| async move {
            // The client's echo response is the payload: at the limit, it reaches the server.
            let measurement = drive_echo_round_trip(&mut stage, &mut framed, &echo_handle, &[1; LIMIT]).await;
            assert!(
                measurement.is_some(),
                "the echo response at the limit did not reach the server"
            );

            let measurement = drive_echo_round_trip(&mut stage, &mut framed, &echo_handle, &[2; LIMIT + 1]).await;
            assert!(measurement.is_none(), "the oversized echo response reached the server");
            assert!(!echo_handle.is_channel_open(), "the ECHO channel stayed open");

            // Only the channel closed: the session still delivers a frame.
            display_tx
                .send(DisplayUpdate::Bitmap(incompressible_frame(
                    DESKTOP_WIDTH,
                    DESKTOP_HEIGHT,
                )))
                .unwrap();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut session_alive = false;
            while !session_alive && Instant::now() < deadline {
                session_alive = serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            }
            assert!(session_alive, "the session ended");

            (stage, framed)
        },
    )
    .await
}

/// A previous session's queued events must not reach the next connection.
///
/// A `Disconnect` left over from the last session would otherwise end this one
/// as soon as it activates, so the echo round trip never completes.
#[tokio::test]
async fn a_new_connection_starts_without_the_previous_sessions_events() {
    let payload = b"ironrdp stale events e2e".to_vec();
    let echo_payload = payload.clone();
    let stale_disconnect = ServerEvent::Disconnect(ErrorInfo::ProtocolIndependentCode(
        ProtocolIndependentCode::DisconnectedByOtherconnection,
    ));

    client_server_impl(
        Some(vec![stale_disconnect]),
        default_client_config(),
        Vec::new(),
        None,
        |connector| connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(EchoClient::new())),
        move |mut stage, _activation_factory, mut framed, display_tx, echo_handle| async move {
            let _display_tx = display_tx;

            assert!(
                drive_echo_round_trip(&mut stage, &mut framed, &echo_handle, &echo_payload)
                    .await
                    .is_some(),
                "the connection did not survive a Disconnect event queued before it started"
            );

            (stage, framed)
        },
    )
    .await
}

/// A display that cannot start returns a `ServerErrorKind::ErrorInfo` error, and the client gets that code in a Set
/// Error Info PDU, so it can tell the user why the session ended instead of reporting a lost connection.
/// The Disconnect Provider Ultimatum follows the reason.
// oracle: spec MS-RDPBCGR §2.2.5.1.1
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: regression #2301
#[tokio::test]
async fn a_display_that_cannot_start_tells_the_client_why() {
    let error_info = ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges);

    let reasons = Box::pin(run_disconnect_probe(
        true,
        SessionEnd::DisplayFails(Some(error_info)),
        false,
    ))
    .await;

    assert_reason_then_ultimatum(&reasons, error_info);
}

/// A client that is still sending when the display fails gets the reason and the ultimatum too.
/// The server reads what the client sends until the client closes the connection, so the client's writes don't fail
/// before it has read them.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: mutant closing the connection as soon as the last PDU is written
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/transport.c
#[tokio::test]
async fn a_client_still_sending_when_the_display_fails_gets_the_reason_and_the_ultimatum() {
    let error_info = ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges);

    let reasons = Box::pin(run_disconnect_probe(
        true,
        SessionEnd::DisplayFails(Some(error_info)),
        true,
    ))
    .await;

    assert_reason_then_ultimatum(&reasons, error_info);
}

/// A client that did not set `RNS_UD_CS_SUPPORT_ERRINFO_PDU`, as FreeRDP 3 does not, gets no reason when the display
/// cannot start, but still a provider-initiated Disconnect Provider Ultimatum, so it does not take the end of the
/// session for a lost connection and reconnect.
// oracle: spec MS-RDPBCGR §3.1.5.1.1
// oracle: regression #2388
#[tokio::test]
async fn a_display_that_cannot_start_tells_a_client_without_error_info_that_the_server_ended_the_session() {
    let error_info = ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges);

    let reasons = Box::pin(run_disconnect_probe(
        false,
        SessionEnd::DisplayFails(Some(error_info)),
        false,
    ))
    .await;

    assert_ultimatum_only(&reasons);
}

/// Other display errors close the connection with nothing sent.
// oracle: mutant sending a Set Error Info PDU or the Disconnect Provider Ultimatum for a display error that carries no
// error code
#[tokio::test]
async fn a_display_error_without_error_info_sends_no_reason() {
    let reasons = Box::pin(run_disconnect_probe(true, SessionEnd::DisplayFails(None), false)).await;
    assert!(reasons.is_empty(), "{reasons:?}");
}

/// Sends a mouse move every 10 ms for 500 ms, and returns the first write error.
///
/// A socket closed while the client is still sending answers the next input with a reset, so the write after it fails.
/// Writing for a while, rather than once or twice, catches a close at any point in that time, since another write
/// follows it.
/// FreeRDP takes a failed write for a lost connection and never reads the PDUs already sent to it.
/// Tests that use it give the server [`UNHURRIED_CLOSE`], so a slow machine can't make the writes outlast its wait.
async fn keep_sending<S>(framed: &mut Framed<TokioStream<S>>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    let input = pdu::input::fast_path::FastPathInput::new(vec![pdu::input::fast_path::FastPathInputEvent::MouseEvent(
        pdu::input::MousePdu {
            flags: pdu::input::mouse::PointerFlags::MOVE,
            number_of_wheel_rotation_units: 0,
            x_position: 12,
            y_position: 34,
        },
    )])
    .expect("one event");
    let input = encode_vec(&input).expect("encode input");
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        framed.write_all(&input).await?;
    }
    Ok(())
}

/// How long the tests built on [`keep_sending`] let the server wait for the client to close the connection.
/// The client closes it once it has read the reason, which ends the wait at once.
const UNHURRIED_CLOSE: Duration = Duration::from_secs(60);

/// Asserts that the client got `expected` as the reason for the end of the session.
#[track_caller]
fn assert_reason(reason: Option<session::GracefulDisconnectReason>, expected: ErrorInfo) {
    let got = match &reason {
        Some(session::GracefulDisconnectReason::Other(description)) => Some(description.as_str()),
        Some(session::GracefulDisconnectReason::UserInitiated | session::GracefulDisconnectReason::ServerInitiated)
        | None => None,
    };
    // oracle: property round-trip
    assert_eq!(
        got,
        Some(expected.description().as_str()),
        "the client did not get the reason, it got {reason:?}"
    );
}

/// Asserts that the client got the Disconnect Provider Ultimatum and no reason before it.
#[track_caller]
fn assert_ultimatum_only(reasons: &[session::GracefulDisconnectReason]) {
    assert!(
        matches!(reasons, [session::GracefulDisconnectReason::ServerInitiated]),
        "the client did not get the ultimatum alone, it got {reasons:?}"
    );
}

/// Asserts that the client got `expected` in a Set Error Info PDU, then the Disconnect Provider Ultimatum.
#[track_caller]
fn assert_reason_then_ultimatum(reasons: &[session::GracefulDisconnectReason], expected: ErrorInfo) {
    assert!(
        matches!(reasons, [_, session::GracefulDisconnectReason::ServerInitiated]),
        "the client did not get a reason and then the ultimatum, it got {reasons:?}"
    );
    assert_reason(reasons.first().cloned(), expected);
}

/// Reads until the reason the server gives for the end of the session, the end of the stream, or `deadline`.
async fn read_reason<S>(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    framed: &mut Framed<TokioStream<S>>,
    deadline: tokio::time::Instant,
) -> Option<session::GracefulDisconnectReason>
where
    S: AsyncRead + Send + Sync + Unpin,
{
    loop {
        let Ok(Ok((action, frame))) = tokio::time::timeout_at(deadline, framed.read_pdu()).await else {
            return None;
        };
        for output in stage.process(image, action, &frame, None).expect("stage process") {
            if let ActiveStageOutput::Terminate(reason) = output {
                return Some(reason);
            }
        }
    }
}

/// Reads until the end of the stream or `deadline`, and returns every reason the server gives for the end of the
/// session, in order.
async fn read_reasons<S>(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    framed: &mut Framed<TokioStream<S>>,
    deadline: tokio::time::Instant,
) -> Vec<session::GracefulDisconnectReason>
where
    S: AsyncRead + Send + Sync + Unpin,
{
    let mut reasons = Vec::new();
    while let Ok(Ok((action, frame))) = tokio::time::timeout_at(deadline, framed.read_pdu()).await {
        for output in stage.process(image, action, &frame, None).expect("stage process") {
            if let ActiveStageOutput::Terminate(reason) = output {
                reasons.push(reason);
            }
        }
    }
    reasons
}

/// How a session in [`server_close_wait`] ends.
#[derive(Clone, Copy, Debug)]
enum SessionEnding {
    /// `ServerEvent::Disconnect` once the client is connected.
    Disconnect,
    /// The display fails to start with an `ErrorInfo` error.
    DisplayError,
}

/// How the client in [`server_close_wait`] treats the connection once it has read the end of the stream.
#[derive(Clone, Copy, Debug)]
enum ClientClose {
    /// It closes the TLS session with close_notify, then the connection, as FreeRDP does.
    WithCloseNotify,
    /// It closes the connection without close_notify.
    Abruptly,
    /// It keeps the connection open and sends nothing.
    Never,
}

/// How long the tests built on [`server_close_wait`] give the server to finish a connection.
/// It is far above what the server takes, a few milliseconds or the 300 ms bound, and far below the 60 s bound.
const CLOSE_WAIT_LIMIT: Duration = Duration::from_secs(20);

/// The server stops waiting for the client to close the connection as soon as the client closes it, not at the bound.
// oracle: mutant the close wait ignores the client's close and runs to its bound
#[rstest::rstest]
#[tokio::test]
async fn the_server_stops_waiting_once_the_client_closes(
    #[values(SessionEnding::Disconnect, SessionEnding::DisplayError)] ending: SessionEnding,
    #[values(ClientClose::WithCloseNotify, ClientClose::Abruptly)] close: ClientClose,
) {
    let waited = Box::pin(server_close_wait(ending, Duration::from_secs(60), close)).await;
    assert!(
        waited.is_some(),
        "the server was still waiting {CLOSE_WAIT_LIMIT:?} after the client closed the connection"
    );
}

/// The server stops waiting for a client that never closes the connection once the bound passes.
// oracle: mutant the close wait has no time limit
#[rstest::rstest]
#[case::at_the_end_of_a_session(SessionEnding::Disconnect)]
#[case::after_an_error(SessionEnding::DisplayError)]
#[tokio::test]
async fn the_server_stops_waiting_for_a_client_that_never_closes(#[case] ending: SessionEnding) {
    let waited = Box::pin(server_close_wait(
        ending,
        Duration::from_millis(300),
        ClientClose::Never,
    ))
    .await;
    assert!(
        waited.is_some(),
        "the server was still waiting {CLOSE_WAIT_LIMIT:?} for a client that never closes the connection"
    );
}

/// Ends a session as `ending` says, with both of the server's close bounds set to `bound`, and returns how long after
/// the client read the end of the stream the server took to finish the connection, or `None` when it took longer than
/// [`CLOSE_WAIT_LIMIT`].
///
/// The client then treats the connection as `close` says.
async fn server_close_wait(ending: SessionEnding, bound: Duration, close: ClientClose) -> Option<Duration> {
    let identity = test_tls_identity();
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let finished = Arc::new(StdMutex::new(None));
    let builder = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(identity.make_acceptor().expect("failed to build TLS acceptor"))
        .with_input_handler(TestInputHandler);
    let builder = match ending {
        SessionEnding::Disconnect => builder.with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        }),
        SessionEnding::DisplayError => builder.with_display_handler(FailingDisplay {
            error_info: Some(ErrorInfo::ProtocolIndependentCode(
                ProtocolIndependentCode::ServerInsufficientPrivileges,
            )),
        }),
    };
    let mut server = builder
        .with_connection_handler(Some(Box::new(RecordDisconnection(Arc::clone(&finished)))))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    server.set_close_timeout_for_test(bound);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });

        let server_addr = local_addr_of(&ev).await;
        let (mut framed, _) = connect_client(server_addr, |client_addr| {
            connector::ClientConnector::new(default_client_config(), client_addr)
        })
        .await;
        if matches!(ending, SessionEnding::Disconnect) {
            ev.send(ServerEvent::Disconnect(DISCONNECT_REASON)).unwrap();
        }

        // The server's shutdown ends the stream once it has sent its last PDUs.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Ok(Ok(_)) = tokio::time::timeout_at(deadline, framed.read_pdu()).await {}
        let read_the_end = Instant::now();
        let kept_open = match close {
            ClientClose::WithCloseNotify => {
                use tokio::io::AsyncWriteExt as _;

                let (mut stream, _) = framed.into_inner();
                let _ = stream.shutdown().await;
                None
            }
            ClientClose::Abruptly => {
                drop(framed);
                None
            }
            ClientClose::Never => Some(framed),
        };

        let mut waited = None;
        while read_the_end.elapsed() < CLOSE_WAIT_LIMIT {
            if finished.lock().unwrap().is_some() {
                waited = Some(read_the_end.elapsed());
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        drop(kept_open);
        drop(display_tx);
        server_task.abort();
        waited
    }))
    .await
}

struct FailingDisplay {
    error_info: Option<ErrorInfo>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for FailingDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: DESKTOP_WIDTH,
            height: DESKTOP_HEIGHT,
        }
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Err(match self.error_info {
            Some(error_info) => server::ServerError::new("display", server::ServerErrorKind::ErrorInfo(error_info)),
            None => server::ServerError::new("display", server::ServerErrorKind::Reason("capture failed".to_owned())),
        })
    }
}

/// A client that did not set `RNS_UD_CS_SUPPORT_ERRINFO_PDU`, as FreeRDP 3 does not, gets no reason when the server
/// disconnects it, but still a provider-initiated Disconnect Provider Ultimatum, so it can tell the server ended the
/// session from a lost connection.
// oracle: spec MS-RDPBCGR §3.1.5.1.1
// oracle: regression #2384
#[tokio::test]
async fn a_disconnect_tells_a_client_without_error_info_that_the_server_ended_the_session() {
    let reasons = Box::pin(run_disconnect_probe(false, SessionEnd::Disconnect, false)).await;
    assert_ultimatum_only(&reasons);
}

/// A client that set `RNS_UD_CS_SUPPORT_ERRINFO_PDU` gets the reason in a Set Error Info PDU, then the Disconnect
/// Provider Ultimatum.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
#[tokio::test]
async fn a_disconnect_tells_an_error_info_client_the_reason_before_the_ultimatum() {
    let reasons = Box::pin(run_disconnect_probe(true, SessionEnd::Disconnect, false)).await;
    assert_reason_then_ultimatum(&reasons, DISCONNECT_REASON);
}

// oracle: property round-trip
#[rstest::rstest]
#[case::user_logoff(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::LogoffByUser))]
#[case::api_logoff(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::RpcInitiatedLogoff))]
#[case::idle_timeout(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::IdleTimeout))]
#[case::insufficient_privileges(ErrorInfo::ProtocolIndependentCode(
    ProtocolIndependentCode::ServerInsufficientPrivileges
))]
#[case::no_license_server(ErrorInfo::ProtocolIndependentLicensingCode(
    ProtocolIndependentLicensingCode::NoLicenseServer
))]
#[case::broker_destination_not_found(ErrorInfo::ProtocolIndependentConnectionBrokerCode(
    ProtocolIndependentConnectionBrokerCode::DestinationNotFound
))]
#[case::invalid_channel_id(ErrorInfo::RdpSpecificCode(RdpSpecificCode::InvalidChannelId))]
#[tokio::test]
async fn server_disconnect_reason_remains_typed_through_tls(#[case] reason: ErrorInfo) {
    let (legacy_reason, metadata) = run_client_server_disconnect(ServerEvent::Disconnect(reason)).await;
    assert_reason(Some(legacy_reason), reason);
    assert_eq!(metadata, vec![reason], "typed metadata precedes legacy termination");
}

// oracle: regression Devolutions/IronRDP#2744 (do not reuse metadata for an unclassified disconnect)
#[tokio::test]
async fn server_disconnect_without_error_info_does_not_invoke_handler() {
    let (legacy_reason, metadata) = run_client_server_disconnect(ServerEvent::Disconnect(
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::None),
    ))
    .await;
    assert!(matches!(
        legacy_reason,
        session::GracefulDisconnectReason::ServerInitiated
    ));
    assert!(metadata.is_empty());
}

// oracle: regression Devolutions/IronRDP#2744 (local termination has no server metadata)
#[tokio::test]
async fn locally_closed_client_does_not_invoke_server_error_info_handler() {
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let config = shutdown_test_client_config(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), USERNAME, PASSWORD, false);
    let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(1);
    let (metadata_tx, metadata_rx) = std::sync::mpsc::channel();
    let client = RdpClient::new(config, output_tx).with_server_error_info_handler(Box::new(move |info| {
        metadata_tx.send(info).expect("record server error info");
    }));
    client.input_sender().request_close();
    // With every client feature this suite enables, the run future is over clippy's large_futures limit.
    Box::pin(client.run()).await;
    assert!(matches!(
        output_rx.recv().await,
        Some(RdpOutputEvent::Terminated(Ok(
            session::GracefulDisconnectReason::UserInitiated
        )))
    ));
    assert_eq!(metadata_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
}

// oracle: spec MS-RDPBCGR §3.1.5.1.1 A user ending the session on the server sends rn-user-requested.
#[tokio::test]
async fn user_requested_disconnect_on_server_reaches_the_client_without_an_error() {
    let (reason, metadata) = run_client_server_disconnect(ServerEvent::UserRequestedDisconnect).await;
    assert!(matches!(reason, session::GracefulDisconnectReason::UserInitiated));
    assert!(metadata.is_empty());
}

async fn run_client_server_disconnect(event: ServerEvent) -> (session::GracefulDisconnectReason, Vec<ErrorInfo>) {
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let server = tls_server(TestDisplay {
        rx: Arc::new(Mutex::new(display_rx)),
        offers_display_control: false,
    });
    let events = server.event_sender().clone();
    with_server(server, display_tx, move |address, _, _, display_tx| async move {
        let _display_tx = display_tx;
        let config = shutdown_test_client_config(address, USERNAME, PASSWORD, false);
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let (metadata_tx, metadata_rx) = std::sync::mpsc::channel();
        let client = RdpClient::new(config, output_tx).with_server_error_info_handler(Box::new(move |info| {
            metadata_tx.send(info).expect("record server error info");
        }));
        let client_task = tokio::task::spawn_local(client.run());
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            let mut event = Some(event);
            loop {
                match output_rx.recv().await.expect("client output") {
                    RdpOutputEvent::Connected => {
                        events
                            .send(event.take().expect("connected once"))
                            .expect("disconnect client");
                    }
                    RdpOutputEvent::Terminated(result) => {
                        break Ok((result, metadata_rx.try_iter().collect()));
                    }
                    RdpOutputEvent::ConnectionFailure(error) => return Err(error),
                    _ => {}
                }
            }
        })
        .await
        .expect("client terminates")
        .expect("client connects");
        client_task.await.expect("client task");
        assert_eq!(
            metadata_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "metadata must be delivered exactly once"
        );
        (result.0.expect("legacy graceful termination"), result.1)
    })
    .await
}

/// A client that is behind on reading when the server disconnects it, and still sending input, gets the reason and
/// the ultimatum too.
/// A client decoding a stream falls that far behind, and one with a user at it keeps sending.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: mutant closing the connection as soon as the last PDU is written
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/transport.c
#[tokio::test]
async fn a_client_still_sending_when_the_server_disconnects_it_gets_the_reason_and_the_ultimatum() {
    let reasons = Box::pin(run_disconnect_probe(true, SessionEnd::Disconnect, true)).await;
    assert_reason_then_ultimatum(&reasons, DISCONNECT_REASON);
}

/// A client on a connection without TLS that is behind on reading when the server disconnects it, and still sending
/// input, gets the reason and the ultimatum too.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: mutant closing the connection as soon as the last PDU is written
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/transport.c
#[tokio::test]
async fn a_client_still_sending_on_a_plain_connection_gets_the_reason_and_the_ultimatum() {
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    server.set_close_timeout_for_test(UNHURRIED_CLOSE);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    let session = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });

        let server_addr = local_addr_of(&ev).await;
        // Connect over plain TCP, requesting PROTOCOL_RDP with neither TLS nor CredSSP.
        let (mut framed, connection_result) = {
            let tcp_stream = TcpStream::connect(server_addr).await.expect("TCP connect");
            let client_addr = tcp_stream.local_addr().expect("local_addr");
            let mut framed = ironrdp_tokio::TokioFramed::new(tcp_stream);
            let mut connector = connector::ClientConnector::new(
                connector::Config {
                    enable_tls: false,
                    enable_credssp: false,
                    enable_standard_rdp_security: true,
                    ..default_client_config()
                },
                client_addr,
            );
            let should_upgrade = ironrdp_async::connect_begin(&mut framed, &mut connector)
                .await
                .expect("begin connection");
            let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
            let connection_result = ironrdp_async::connect_finalize(
                upgraded,
                connector,
                &mut framed,
                &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                "localhost".into(),
                Vec::new(),
                None,
            )
            .await
            .and_then(connector::ConnectionOutcome::into_connected)
            .expect("finalize connection");
            (framed, connection_result)
        };
        let mut stage = ActiveStageBuilder {
            static_channels: connection_result.static_channels,
            user_channel_id: connection_result.user_channel_id,
            io_channel_id: connection_result.io_channel_id,
            message_channel_id: connection_result.message_channel_id,
            share_id: connection_result.share_id,
            compression_type: connection_result.compression_type,
            enable_server_pointer: connection_result.enable_server_pointer,
            pointer_software_rendering: connection_result.pointer_software_rendering,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

        ev.send(ServerEvent::Disconnect(DISCONNECT_REASON)).unwrap();
        keep_sending(&mut framed)
            .await
            .expect("the client's input failed while the server ended the session");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let reasons = read_reasons(&mut stage, &mut image, &mut framed, deadline).await;

        drop(display_tx);
        server_task.abort();
        reasons
    }));
    let reasons = tokio::time::timeout(SESSION_TIMEOUT, session)
        .await
        .expect("the client and server sessions ended");

    assert_reason_then_ultimatum(&reasons, DISCONNECT_REASON);
}

/// A client that didn't set `RNS_UD_CS_SUPPORT_ERRINFO_PDU` and whose reconnect the server refuses learns from the
/// Disconnect Provider Ultimatum that the server ended the connection, instead of finding it closed.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/rdp.c
#[rstest::rstest]
#[case::unknown_cookie(SessionEnd::RefusedReconnect)]
#[case::connection_binder(SessionEnd::ReconnectWithConnectionBinder)]
#[tokio::test]
async fn a_refused_reconnect_tells_a_client_without_error_info_that_the_server_ended_the_connection(
    #[case] end: SessionEnd,
) {
    let reasons = Box::pin(run_disconnect_probe(false, end, false)).await;
    assert_ultimatum_only(&reasons);
}

/// A client that set `RNS_UD_CS_SUPPORT_ERRINFO_PDU` and whose reconnect the server refuses gets the reason, then the
/// Disconnect Provider Ultimatum.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/rdp.c
#[rstest::rstest]
#[case::unknown_cookie(SessionEnd::RefusedReconnect)]
#[case::connection_binder(SessionEnd::ReconnectWithConnectionBinder)]
#[tokio::test]
async fn a_refused_reconnect_tells_an_error_info_client_the_reason_before_the_ultimatum(#[case] end: SessionEnd) {
    let reasons = Box::pin(run_disconnect_probe(true, end, false)).await;
    // oracle: spec MS-RDPBCGR §3.3.5.7.1.1
    assert_reason_then_ultimatum(
        &reasons,
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges),
    );
}

/// A client that set `RNS_UD_CS_SUPPORT_ERRINFO_PDU`, whose reconnect the server refuses, and that is still sending
/// input gets the reason and the ultimatum too.
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: mutant closing the connection as soon as the last PDU is written
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/transport.c
#[rstest::rstest]
#[case::unknown_cookie(SessionEnd::RefusedReconnect)]
#[case::connection_binder(SessionEnd::ReconnectWithConnectionBinder)]
#[tokio::test]
async fn a_refused_reconnect_still_reaches_a_client_that_keeps_sending(#[case] end: SessionEnd) {
    let reasons = Box::pin(run_disconnect_probe(true, end, true)).await;
    // oracle: spec MS-RDPBCGR §3.3.5.7.1.1
    assert_reason_then_ultimatum(
        &reasons,
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges),
    );
}

/// A client that another client takes the session from, and that did not set `RNS_UD_CS_SUPPORT_ERRINFO_PDU`, gets no
/// reason, but still a provider-initiated Disconnect Provider Ultimatum, so it does not reconnect and take the session
/// back.
// oracle: spec MS-RDPBCGR §3.1.5.1.1
// oracle: spec MS-RDPBCGR §3.3.5.7.1
#[tokio::test]
async fn a_takeover_tells_a_client_without_error_info_that_the_server_ended_the_session() {
    let reasons = Box::pin(run_disconnect_probe(false, SessionEnd::Takeover, false)).await;
    assert_ultimatum_only(&reasons);
}

/// A client that another client takes the session from gets `ERRINFO_DISCONNECTED_BY_OTHERCONNECTION` in a Set Error
/// Info PDU, then the Disconnect Provider Ultimatum.
/// MS-RDPBCGR 2.2.5.1.1 defines that code as "another user connected to the server, forcing the disconnection of the
/// current connection".
// oracle: spec MS-RDPBCGR §1.3.1.4.3
// oracle: spec MS-RDPBCGR §2.2.5.1.1
#[tokio::test]
async fn a_takeover_tells_an_error_info_client_the_reason_before_the_ultimatum() {
    let reasons = Box::pin(run_disconnect_probe(true, SessionEnd::Takeover, false)).await;
    assert_reason_then_ultimatum(
        &reasons,
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::DisconnectedByOtherconnection),
    );
}

const DISCONNECT_REASON: ErrorInfo =
    ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::RpcInitiatedDisconnectByuser);

/// How [`run_disconnect_probe`] ends the session.
#[derive(Clone, Copy, Debug)]
enum SessionEnd {
    /// The display fails to start with this code, or with a plain error.
    DisplayFails(Option<ErrorInfo>),
    /// `ServerEvent::Disconnect(DISCONNECT_REASON)` once the client is connected.
    Disconnect,
    /// The client presents an auto-reconnect cookie the server doesn't hold, and the credential validator rejects its
    /// logon, so the server refuses the reconnect whether it refuses the cookie or falls back to the Client Info
    /// credentials.
    RefusedReconnect,
    /// The client presents the auto-reconnect cookie the server holds, but the server has a connection binder, and it
    /// refuses an auto-reconnect it can't restore to a credential-bound connection before any binding.
    ReconnectWithConnectionBinder,
    /// A second client logs in and takes the session over.
    Takeover,
}

/// Connects a client that sets `RNS_UD_CS_SUPPORT_ERRINFO_PDU` when `error_info` is true, ends the session as `end`
/// says, and returns every reason the client got for the end, in order.
/// It asserts that the server then closes the TLS session with close_notify before the deadline.
///
/// With `client_keeps_sending`, the client sends input while the server ends the session, before it reads anything,
/// as [`keep_sending`] describes.
async fn run_disconnect_probe(
    error_info: bool,
    end: SessionEnd,
    client_keeps_sending: bool,
) -> Vec<session::GracefulDisconnectReason> {
    let (mut server, display_tx, config) = match end {
        SessionEnd::DisplayFails(code) => (
            tls_server(FailingDisplay { error_info: code }),
            None,
            default_client_config(),
        ),
        SessionEnd::Disconnect | SessionEnd::RefusedReconnect | SessionEnd::ReconnectWithConnectionBinder => {
            let (display_tx, display_rx) = mpsc::unbounded_channel();
            let display = TestDisplay {
                rx: Arc::new(Mutex::new(display_rx)),
                offers_display_control: false,
            };
            (tls_server(display), Some(display_tx), default_client_config())
        }
        SessionEnd::Takeover => {
            let (server, display_tx) = hybrid_server();
            (server, Some(display_tx), hybrid_client_config())
        }
    };
    if client_keeps_sending {
        server.set_close_timeout_for_test(UNHURRIED_CLOSE);
    }
    match end {
        SessionEnd::DisplayFails(_) | SessionEnd::Disconnect | SessionEnd::Takeover => {}
        SessionEnd::RefusedReconnect => {
            server.set_auto_reconnect_cookie(Some(HELD_COOKIE));
            server.set_credential_validator(Some(Arc::new(RejectingValidator)));
        }
        SessionEnd::ReconnectWithConnectionBinder => {
            server.set_auto_reconnect_cookie(Some(HELD_COOKIE));
            server.set_connection_binder(Some(Arc::new(RejectingBinder)));
        }
    }
    let ev = server.event_sender().clone();
    let opted_out = Arc::new(AtomicBool::new(false));

    let local = tokio::task::LocalSet::new();
    let (reasons, close) = Box::pin(local.run_until({
        let opted_out = Arc::clone(&opted_out);
        async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let make_connector = |client_addr| {
                let connector = connector::ClientConnector::new(config.clone(), client_addr);
                match end {
                    SessionEnd::DisplayFails(_) | SessionEnd::Disconnect | SessionEnd::Takeover => connector,
                    SessionEnd::RefusedReconnect => connector.with_auto_reconnect_cookie(ServerAutoReconnect {
                        logon_id: 1,
                        random_bits: [0x66; 16],
                    }),
                    SessionEnd::ReconnectWithConnectionBinder => connector.with_auto_reconnect_cookie(HELD_COOKIE),
                }
            };
            let (mut framed, connection_result) =
                connect_client_with(server_addr, make_connector, |stream| ErrorInfoOptOut {
                    inner: stream,
                    enabled: !error_info,
                    opted_out,
                })
                .await
                .expect("finalize connection");
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            let _second = match end {
                SessionEnd::Disconnect => {
                    ev.send(ServerEvent::Disconnect(DISCONNECT_REASON)).unwrap();
                    None
                }
                SessionEnd::DisplayFails(_)
                | SessionEnd::RefusedReconnect
                | SessionEnd::ReconnectWithConnectionBinder => None,
                // The second client holds the session until the probe ends.
                SessionEnd::Takeover => {
                    let connect = connect_client(server_addr, |client_addr| {
                        connector::ClientConnector::new(hybrid_client_config(), client_addr)
                    });
                    let second = tokio::time::timeout(Duration::from_secs(10), connect)
                        .await
                        .expect("the authenticated newcomer must be served (Preempt), not queued");
                    Some(second)
                }
            };
            if client_keeps_sending {
                keep_sending(&mut framed)
                    .await
                    .expect("the client's input failed while the server ended the session");
            }

            // Read until the ultimatum, the end of the stream, or the deadline.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut reasons = Vec::new();
            while !matches!(reasons.last(), Some(session::GracefulDisconnectReason::ServerInitiated)) {
                let Some(reason) = read_reason(&mut stage, &mut image, &mut framed, deadline).await else {
                    break;
                };
                reasons.push(reason);
            }

            // `None` when the deadline passes before the server closes the connection.
            let close = {
                use tokio::io::AsyncReadExt as _;

                let (mut stream, _) = framed.into_inner();
                let mut buf = [0u8; 1];
                tokio::time::timeout_at(deadline, stream.read(&mut buf)).await.ok()
            };

            drop(display_tx);
            server_task.abort();
            (reasons, close)
        }
    }))
    .await;

    assert_eq!(
        opted_out.load(Ordering::Relaxed),
        !error_info,
        "the client's RNS_UD_CS_SUPPORT_ERRINFO_PDU was not cleared"
    );
    // oracle: spec RFC 8446 §6.1
    assert!(
        matches!(close, Some(Ok(0))),
        "the server did not close the TLS session with close_notify after {reasons:?}, the next read gave {close:?}"
    );
    reasons
}

/// A server on loopback that takes TLS logins with [`USERNAME`] and [`PASSWORD`] and shows `display`.
fn tls_server(display: impl RdpServerDisplay + 'static) -> RdpServer {
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(
            test_tls_identity()
                .make_acceptor()
                .expect("failed to build TLS acceptor"),
        )
        .with_input_handler(TestInputHandler)
        .with_display_handler(display)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    server
}

/// The auto-reconnect cookie the server in [`run_disconnect_probe`] holds for a reconnect.
const HELD_COOKIE: ServerAutoReconnect = ServerAutoReconnect {
    logon_id: 1,
    random_bits: [0x5a; 16],
};

/// Binds no connection; the refusals in [`run_disconnect_probe`] happen before any binding.
struct RejectingBinder;

#[async_trait::async_trait]
impl server::ConnectionBinder for RejectingBinder {
    async fn bind_connection(
        &self,
        _credentials: &server::Credentials,
        _desktop_size: DesktopSize,
    ) -> ServerResult<server::BoundConnection> {
        Err(server::ServerError::reason("test binder", "no session to bind"))
    }
}

/// Clears `RNS_UD_CS_SUPPORT_ERRINFO_PDU` in the client's MCS Connect Initial before TLS encrypts it, when `enabled`.
struct ErrorInfoOptOut<S> {
    inner: S,
    enabled: bool,
    opted_out: Arc<AtomicBool>,
}

impl<S: AsyncRead + Unpin> AsyncRead for ErrorInfoOptOut<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ErrorInfoOptOut<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let patched = (this.enabled && !this.opted_out.load(Ordering::Relaxed))
            .then(|| connect_initial_without_error_info(buf))
            .flatten();
        let Some(patched) = patched else {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        };
        let written = Pin::new(&mut this.inner).poll_write(cx, &patched);
        if let Poll::Ready(Ok(written)) = written
            && written == patched.len()
        {
            this.opted_out.store(true, Ordering::Relaxed);
        }
        written
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Re-encodes `frame` with `RNS_UD_CS_SUPPORT_ERRINFO_PDU` cleared, if it is an MCS Connect Initial that sets it.
fn connect_initial_without_error_info(frame: &[u8]) -> Option<Vec<u8>> {
    let data = decode::<X224<X224Data<'_>>>(frame).ok()?.0.data;
    let initial = decode::<pdu::mcs::ConnectInitial>(&data).ok()?;
    let mut blocks = initial.conference_create_request.into_gcc_blocks();
    let flags = blocks.core.optional_data.early_capability_flags.as_mut()?;
    if !flags.contains(gcc::ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU) {
        return None;
    }
    flags.remove(gcc::ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU);
    let initial = pdu::mcs::ConnectInitial {
        conference_create_request: gcc::ConferenceCreateRequest::new(blocks).ok()?,
        ..initial
    };
    let mut buf = pdu::WriteBuf::new();
    connector::encode_x224_packet(&initial, &mut buf).ok()?;
    Some(buf.filled().to_vec())
}

#[tokio::test]
async fn display_control_channel_is_created_when_the_display_offers_it() {
    let (echo_started, display_control_started) = run_display_control_probe(true).await;

    assert!(
        echo_started,
        "the echo channel must open for the probe to mean anything"
    );
    assert!(
        display_control_started,
        "a display that offers Display Control must get the channel created on the client"
    );
}

#[tokio::test]
async fn display_control_channel_is_not_created_when_the_display_declines_it() {
    let (echo_started, display_control_started) = run_display_control_probe(false).await;

    assert!(
        echo_started,
        "the echo channel must open for the probe to mean anything"
    );
    assert!(
        !display_control_started,
        "a display that declines Display Control must not get the channel created on the client"
    );
}

/// Serves the client until the echo channel has opened and the connection then goes quiet, for at most 5 seconds.
///
/// The server sends the Create request for every dynamic channel together, in its reply to the client's capabilities,
/// so once the echo channel has opened and the connection goes quiet, every one of them has been processed.
async fn serve_until_dynamic_channels_settle(
    stage: &mut ActiveStage,
    framed: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
    image: &mut DecodedImage,
    echo_started: &AtomicBool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut settled = false;
    while !settled && Instant::now() < deadline {
        settled = !serve_one_pdu(stage, framed, image).await && echo_started.load(Ordering::Relaxed);
    }
}

/// Connects a real client that registers a Display Control channel and an
/// echo channel, and reports whether each was created by the server.
///
/// The server sends the Create request for every dynamic channel together, in
/// its reply to the client's capabilities. Once the echo channel has opened and
/// the connection then goes quiet, every one of them has been processed, so the
/// answer for Display Control is final whatever order the channels were
/// registered in.
async fn run_display_control_probe(offers_display_control: bool) -> (bool, bool) {
    let echo_started = Arc::new(AtomicBool::new(false));
    let display_control_started = Arc::new(AtomicBool::new(false));

    let connector_echo = Arc::clone(&echo_started);
    let connector_display_control = Arc::clone(&display_control_started);
    let observed_echo = Arc::clone(&echo_started);

    client_server_with_display(
        move |rx| TestDisplay {
            rx,
            offers_display_control,
        },
        None,
        default_client_config(),
        Vec::new(),
        TestServerOptions::default(),
        move |connector| {
            connector.with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(StartRecorder::new(
                        ironrdp::displaycontrol::CHANNEL_NAME,
                        connector_display_control,
                    ))
                    .with_dynamic_channel(StartRecorder::new(ironrdp::echo::CHANNEL_NAME, connector_echo)),
            )
        },
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            serve_until_dynamic_channels_settle(&mut stage, &mut framed, &mut image, &observed_echo).await;

            (stage, framed)
        },
    )
    .await;

    (
        echo_started.load(Ordering::Relaxed),
        display_control_started.load(Ordering::Relaxed),
    )
}

/// A client that sets RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL gets the graphics pipeline channel, and the display gets the
/// connection's EGFX server.
/// This shows the probe sees the channel at all, which the test below relies on to mean anything.
// oracle: mutant the graphics pipeline held back from a client that advertises it, or its server kept from the display
#[tokio::test]
async fn egfx_channel_is_created_for_a_client_that_advertises_it() {
    let probe = run_egfx_probe(true, EgfxRegistration::GfxFactory, false).await;

    probe.assert_settled();
    assert!(
        probe.egfx_started,
        "a client that advertises the graphics pipeline must get the channel created"
    );
    assert!(
        probe.egfx_servers.contains(&true),
        "the display must get the EGFX server of a client that advertises the graphics pipeline"
    );
}

/// A client implementing the graphics pipeline sets RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL in the earlyCapabilityFlags of
/// its Client Core Data to indicate support, per MS-RDPEGFX [1.5.1] Client Implementation Requirements, so a client
/// that leaves it clear isn't offered the channel, even with an EGFX factory configured and an EGFX listener on the
/// client.
///
/// [1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f75a7d5c-141d-4bbc-8b27-3299378f8ac6
// oracle: mutant a server that offers the graphics pipeline to a client that didn't advertise it
#[tokio::test]
async fn egfx_channel_is_not_created_for_a_client_that_does_not_advertise_it() {
    let probe = run_egfx_probe(false, EgfxRegistration::GfxFactory, false).await;

    probe.assert_settled();
    assert!(
        !probe.egfx_started,
        "a client that didn't advertise the graphics pipeline must not get the channel created"
    );
    // oracle: mutant handing the display an EGFX server whose channel is never offered
    assert!(
        !probe.egfx_servers.contains(&true),
        "the display must not get an EGFX server for a client that didn't advertise the graphics pipeline"
    );
}

/// A client that sets RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL gets a GraphicsPipelineServer added as a plain dynamic
/// channel, through a dynamic channel factory and with no EGFX factory.
/// This shows the probe sees a channel registered this way at all, which the test below relies on to mean anything.
// oracle: mutant the graphics pipeline held back from a client that advertises it when no EGFX factory registered it
#[tokio::test]
async fn egfx_registered_as_a_dynamic_channel_is_created_for_a_client_that_advertises_it() {
    let probe = run_egfx_probe(true, EgfxRegistration::DynamicChannel, false).await;

    probe.assert_settled();
    assert!(
        probe.egfx_started,
        "a client that advertises the graphics pipeline must get the dynamically registered channel"
    );
}

/// The flag decides the channel whether an EGFX factory registered it or a dynamic channel factory added a
/// GraphicsPipelineServer directly, so the latter isn't offered to a client that leaves
/// RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL clear either.
/// MS-RDPEGFX [1.5.1] Client Implementation Requirements makes the flag the client's signal of support.
///
/// [1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f75a7d5c-141d-4bbc-8b27-3299378f8ac6
// oracle: mutant a server that offers the graphics pipeline to a client that didn't advertise it
// oracle: mutant a graphics pipeline check that only finds the channel an EGFX factory registers
#[tokio::test]
async fn egfx_registered_as_a_dynamic_channel_is_not_created_for_a_client_that_does_not_advertise_it() {
    let probe = run_egfx_probe(false, EgfxRegistration::DynamicChannel, false).await;

    probe.assert_settled();
    assert!(
        !probe.egfx_started,
        "a client that didn't advertise the graphics pipeline must not get the dynamically registered channel"
    );
}

/// A client that sets RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL keeps its graphics pipeline when the server reactivates it.
/// A Deactivation-Reactivation Sequence (MS-RDPBCGR 1.3.1.3) doesn't repeat the Basic Settings Exchange that carried
/// the flag, so the display gets the connection's EGFX server again after one.
// oracle: mutant a server that drops the graphics pipeline when it reactivates a client that advertised it
#[tokio::test]
async fn egfx_server_is_kept_across_a_reactivation() {
    let probe = run_egfx_probe(true, EgfxRegistration::GfxFactory, true).await;

    let egfx_servers = &probe.egfx_servers;
    assert!(
        2 <= egfx_servers.len() && egfx_servers.first() == Some(&true) && egfx_servers.last() == Some(&true),
        "the display must get the EGFX server at activation and again after the reactivation, got {egfx_servers:?}"
    );
}

/// How the server under test registers the graphics pipeline.
enum EgfxRegistration {
    /// Through an EGFX factory, which also hands the display the connection's EGFX server.
    GfxFactory,
    /// As a plain dynamic channel, through a dynamic channel factory.
    DynamicChannel,
}

/// Adds a GraphicsPipelineServer to each connection's dynamic channels.
struct DynamicEgfxChannel;

impl server::DynamicChannelFactory for DynamicEgfxChannel {
    fn attach(&self, channels: ironrdp_dvc::DrdynvcServer) -> ironrdp_dvc::DrdynvcServer {
        channels.with_dynamic_channel(ironrdp_egfx::server::GraphicsPipelineServer::new(Box::new(
            TestGfxHandler {
                caps_tx: mpsc::unbounded_channel().0,
            },
        )))
    }
}

/// What one connection showed of the graphics pipeline.
struct EgfxProbe {
    echo_started: bool,
    egfx_started: bool,
    /// Whether the display was handed an EGFX server, each time the server asked it for updates.
    egfx_servers: Vec<bool>,
}

impl EgfxProbe {
    /// Asserts the server created a dynamic channel at all, so the probe's other answers mean something.
    fn assert_settled(&self) {
        // oracle: mutant a server that creates no dynamic channel, which would let the negative tests pass on nothing
        assert!(
            self.echo_started,
            "the echo channel must open for the probe to mean anything"
        );
    }
}

/// Connects a real client that registers an EGFX channel and an echo channel, with `support_dyn_vc_gfx_protocol` as
/// given, to a server that registers the graphics pipeline as `registration` says, and reports what the server created.
///
/// The server asks the display for updates before any dynamic channel exists, so both answers are final once the
/// dynamic channels have settled.
/// With `reactivate`, the probe then resizes the display, which makes the server deactivate and reactivate the session,
/// and serves the client for at most 5 seconds until the server asks the display for updates again.
async fn run_egfx_probe(
    support_dyn_vc_gfx_protocol: bool,
    registration: EgfxRegistration,
    reactivate: bool,
) -> EgfxProbe {
    let echo_started = Arc::new(AtomicBool::new(false));
    let egfx_started = Arc::new(AtomicBool::new(false));
    let egfx_servers = Arc::new(StdMutex::new(Vec::new()));

    let connector_echo = Arc::clone(&echo_started);
    let connector_egfx = Arc::clone(&egfx_started);
    let observed_echo = Arc::clone(&echo_started);
    let display_egfx_servers = Arc::clone(&egfx_servers);
    let observed_egfx_servers = Arc::clone(&egfx_servers);

    client_server_with_display(
        move |rx| EgfxServerRecorder {
            display: TestDisplay {
                rx,
                offers_display_control: true,
            },
            egfx_servers: display_egfx_servers,
        },
        None,
        connector::Config {
            support_dyn_vc_gfx_protocol,
            ..default_client_config()
        },
        Vec::new(),
        match registration {
            EgfxRegistration::GfxFactory => TestServerOptions {
                gfx_factory: Some(Box::new(TestGfxFactory {
                    caps_tx: mpsc::unbounded_channel().0,
                })),
                ..Default::default()
            },
            EgfxRegistration::DynamicChannel => TestServerOptions {
                dynamic_channel_factory: Some(Box::new(DynamicEgfxChannel)),
                ..Default::default()
            },
        },
        move |connector| {
            connector.with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(StartRecorder::new(ironrdp_egfx::CHANNEL_NAME, connector_egfx))
                    .with_dynamic_channel(StartRecorder::new(ironrdp::echo::CHANNEL_NAME, connector_echo)),
            )
        },
        move |mut stage, activation_factory, mut framed, display_tx, _echo_handle| async move {
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            serve_until_dynamic_channels_settle(&mut stage, &mut framed, &mut image, &observed_echo).await;

            if reactivate {
                display_tx
                    .send(DisplayUpdate::Resize(DesktopSize {
                        width: 2048,
                        height: 2048,
                    }))
                    .unwrap();
                'deactivated: loop {
                    let (action, frame) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                        .await
                        .expect("the server deactivated the session")
                        .expect("read PDU");
                    for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                        match output {
                            ActiveStageOutput::ResponseFrame(frame) => {
                                framed.write_all(&frame).await.expect("write response frame");
                            }
                            ActiveStageOutput::DeactivateAll => break 'deactivated,
                            _ => {}
                        }
                    }
                }
                run_reactivation(&mut stage, &activation_factory, &mut framed).await;

                let mut image = DecodedImage::new(PixelFormat::RgbA32, 2048, 2048);
                let deadline = Instant::now() + Duration::from_secs(5);
                while observed_egfx_servers.lock().unwrap().len() < 2 && Instant::now() < deadline {
                    serve_one_pdu(&mut stage, &mut framed, &mut image).await;
                }
            }

            (stage, framed)
        },
    )
    .await;

    EgfxProbe {
        echo_started: echo_started.load(Ordering::Relaxed),
        egfx_started: egfx_started.load(Ordering::Relaxed),
        egfx_servers: egfx_servers.lock().unwrap().clone(),
    }
}

/// Test display that records, each time the server asks it for updates, whether it was handed an EGFX server.
struct EgfxServerRecorder {
    display: TestDisplay,
    egfx_servers: Arc<StdMutex<Vec<bool>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for EgfxServerRecorder {
    async fn size(&mut self) -> DesktopSize {
        self.display.size().await
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.egfx_servers.lock().unwrap().push(ctx.gfx_handle.is_some());
        self.display.updates(ctx).await
    }

    async fn offers_display_control(&mut self) -> bool {
        self.display.offers_display_control().await
    }
}

/// A client that sets neither INFO_NOAUDIOPLAYBACK nor INFO_REMOTECONSOLEAUDIO gets its audio redirected, per
/// MS-RDPBCGR [2.2.1.11.1.1] Info Packet (TS_INFO_PACKET): "If the INFO_NOAUDIOPLAYBACK flag is not set, then audio
/// redirection SHOULD take place if the INFO_REMOTECONSOLEAUDIO (0x00002000) flag is also not set."
/// So the server starts rdpsnd.
/// This fails if the no-audio check ever holds rdpsnd back from every client, and it shows the probe sees a start at
/// all, which the test below relies on to mean anything.
///
/// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1
#[tokio::test]
async fn rdpsnd_starts_for_a_client_that_wants_audio() {
    assert!(
        run_rdpsnd_probe(connector::AudioPlaybackMode::Client).await,
        "the server never started rdpsnd"
    );
}

/// A client that sets INFO_NOAUDIOPLAYBACK still joins the rdpsnd channel here, and the server leaves it unstarted,
/// since audio redirection MUST NOT take place then, per MS-RDPBCGR [2.2.1.11.1.1] Info Packet (TS_INFO_PACKET).
///
/// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1
#[tokio::test]
async fn rdpsnd_is_not_started_for_a_client_that_asked_for_no_audio() {
    assert!(
        !run_rdpsnd_probe(connector::AudioPlaybackMode::Disabled).await,
        "the server started rdpsnd for a client that asked for no audio"
    );
}

/// Connects a client that joins the rdpsnd channel, with `audio_playback_mode` as given, and returns whether the
/// server started the channel, which is when it asks its sound handler for the formats to offer.
///
/// The client's echo channel opening is the sign that the connection has settled: the server starts its static
/// channels, rdpsnd among them, before any dynamic channel exists.
async fn run_rdpsnd_probe(audio_playback_mode: connector::AudioPlaybackMode) -> bool {
    let rdpsnd_started = Arc::new(AtomicBool::new(false));
    let echo_started = Arc::new(AtomicBool::new(false));
    let connector_echo = Arc::clone(&echo_started);

    let mut client_config = default_client_config();
    client_config.audio_playback_mode = Some(audio_playback_mode);

    client_server_with_connector(
        client_config,
        vec![Box::new(RdpsndProbeFactory(Arc::clone(&rdpsnd_started)))],
        None,
        move |connector| {
            connector
                .with_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)))
                .with_static_channel(
                    DrdynvcClient::new()
                        .with_dynamic_channel(StartRecorder::new(ironrdp::echo::CHANNEL_NAME, connector_echo)),
                )
        },
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            let deadline = Instant::now() + Duration::from_secs(5);
            while !echo_started.load(Ordering::Relaxed) && Instant::now() < deadline {
                serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            }
            assert!(echo_started.load(Ordering::Relaxed), "the connection never settled");

            (stage, framed)
        },
    )
    .await;

    rdpsnd_started.load(Ordering::Relaxed)
}

struct RdpsndProbeFactory(Arc<AtomicBool>);

impl StaticChannelFactory for RdpsndProbeFactory {
    fn attach(&self, acceptor: &mut Acceptor) {
        acceptor.attach_static_channel(RdpsndServer::new(Box::new(RdpsndProbe(Arc::clone(&self.0)))));
    }
}

/// Records whether the rdpsnd server asked for its formats, which it does only when the channel starts.
#[derive(Debug)]
struct RdpsndProbe(Arc<AtomicBool>);

impl RdpsndServerHandler for RdpsndProbe {
    fn get_formats(&self) -> &[AudioFormat] {
        self.0.store(true, Ordering::Relaxed);
        &[]
    }

    fn choose_format<'a>(&mut self, _common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        None
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        Ok(())
    }

    fn stop(&mut self) {}
}

/// The audio sample the test server streams once a format is negotiated.
const AUDIO_SAMPLE: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

/// The one format both the test server and the test client offer.
const AUDIO_FORMAT: AudioFormat = AudioFormat {
    format: WaveFormat::PCM,
    n_channels: 2,
    n_samples_per_sec: 44100,
    n_avg_bytes_per_sec: 176_400,
    n_block_align: 4,
    bits_per_sample: 16,
    data: None,
};

static AUDIO_FORMATS: [AudioFormat; 1] = [AUDIO_FORMAT];

/// What the client played on each audio channel, and the blocks the server saw confirmed.
#[derive(Debug, Default)]
struct AudioProbe {
    dvc_waves: Vec<Vec<u8>>,
    static_waves: Vec<Vec<u8>>,
    confirmed_blocks: Vec<u8>,
}

/// A client that joins `RDPSND`, joins `DRDYNVC` only when `drdynvc` holds, and listens on `AUDIO_PLAYBACK_DVC` only when `audio_dvc` holds.
#[derive(Debug, Clone, Copy)]
struct AudioClient {
    drdynvc: bool,
    audio_dvc: bool,
}

/// Connects `client` to a server streaming one audio sample over `transport`, and serves the session until the server sees the sample confirmed or five seconds pass.
async fn run_audio_probe(transport: RdpsndTransport, client: AudioClient) -> AudioProbe {
    let probe = Arc::new(StdMutex::new(AudioProbe::default()));
    let connector_probe = Arc::clone(&probe);
    let session_probe = Arc::clone(&probe);

    let mut client_config = default_client_config();
    client_config.audio_playback_mode = Some(connector::AudioPlaybackMode::Client);

    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: false,
        },
        None,
        client_config,
        Vec::new(),
        TestServerOptions {
            sound_factory: Some(Box::new(AudioSourceFactory {
                transport,
                sender: Arc::new(StdMutex::new(None)),
                probe: Arc::clone(&probe),
            })),
            ..Default::default()
        },
        move |connector| {
            let connector = connector.with_static_channel(Rdpsnd::new(Box::new(AudioSink {
                probe: Arc::clone(&connector_probe),
                dynamic: false,
            })));
            if !client.drdynvc {
                return connector;
            }
            let drdynvc = DrdynvcClient::new();
            let drdynvc = if client.audio_dvc {
                drdynvc.with_dynamic_channel(RdpsndDvc::new(Box::new(AudioSink {
                    probe: connector_probe,
                    dynamic: true,
                })))
            } else {
                drdynvc
            };
            connector.with_static_channel(drdynvc)
        },
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            let deadline = Instant::now() + Duration::from_secs(5);
            while session_probe.lock().unwrap().confirmed_blocks.is_empty() && Instant::now() < deadline {
                serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            }

            (stage, framed)
        },
    )
    .await;

    let probe = probe.lock().unwrap();
    AudioProbe {
        dvc_waves: probe.dvc_waves.clone(),
        static_waves: probe.static_waves.clone(),
        confirmed_blocks: probe.confirmed_blocks.clone(),
    }
}

// oracle: spec MS-RDPEA §2.1 (AUDIO_PLAYBACK_DVC carries the same PDUs) and §3.1.3 (Windows tries the dynamic channel
// first and the static one only if that fails)
#[tokio::test]
async fn the_dynamic_transport_streams_audio_over_audio_playback_dvc() {
    let probe = run_audio_probe(
        RdpsndTransport::Dynamic,
        AudioClient {
            drdynvc: true,
            audio_dvc: true,
        },
    )
    .await;

    assert_eq!(probe.dvc_waves, [AUDIO_SAMPLE.to_vec()]);
    assert!(probe.static_waves.is_empty());
    assert_eq!(probe.confirmed_blocks, [0]);
}

// oracle: spec MS-RDPEA §3.1.3 (if creating the dynamic channel fails, Windows tries the static channel)
#[tokio::test]
async fn the_dynamic_transport_falls_back_to_rdpsnd_when_the_client_declines_the_dvc() {
    let probe = run_audio_probe(
        RdpsndTransport::Dynamic,
        AudioClient {
            drdynvc: true,
            audio_dvc: false,
        },
    )
    .await;

    assert_eq!(probe.static_waves, [AUDIO_SAMPLE.to_vec()]);
    assert_eq!(probe.confirmed_blocks, [0]);
}

// oracle: spec MS-RDPEA §3.1.3 (a client without DRDYNVC cannot create the dynamic channel, so the static one is tried)
#[tokio::test]
async fn the_dynamic_transport_uses_rdpsnd_for_a_client_without_drdynvc() {
    let probe = run_audio_probe(
        RdpsndTransport::Dynamic,
        AudioClient {
            drdynvc: false,
            audio_dvc: false,
        },
    )
    .await;

    assert_eq!(probe.static_waves, [AUDIO_SAMPLE.to_vec()]);
    assert_eq!(probe.confirmed_blocks, [0]);
}

// oracle: mutant the default transport moving audio off the static channel for existing sound factories
#[tokio::test]
async fn the_default_transport_streams_audio_over_rdpsnd() {
    let probe = run_audio_probe(
        RdpsndTransport::default(),
        AudioClient {
            drdynvc: true,
            audio_dvc: true,
        },
    )
    .await;

    assert_eq!(probe.static_waves, [AUDIO_SAMPLE.to_vec()]);
    assert!(probe.dvc_waves.is_empty());
}

struct AudioSourceFactory {
    transport: RdpsndTransport,
    sender: Arc<StdMutex<Option<UnboundedSender<ServerEvent>>>>,
    probe: Arc<StdMutex<AudioProbe>>,
}

impl ServerEventSender for AudioSourceFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl SoundServerFactory for AudioSourceFactory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(AudioSource {
            formats: vec![AUDIO_FORMAT],
            sender: Arc::clone(&self.sender),
            probe: Arc::clone(&self.probe),
        })
    }

    fn transport(&self) -> RdpsndTransport {
        self.transport
    }
}

/// Streams [`AUDIO_SAMPLE`] once the stream starts, and records the confirmed blocks.
#[derive(Debug)]
struct AudioSource {
    formats: Vec<AudioFormat>,
    sender: Arc<StdMutex<Option<UnboundedSender<ServerEvent>>>>,
    probe: Arc<StdMutex<AudioProbe>>,
}

impl RdpsndServerHandler for AudioSource {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let sender = self.sender.lock().unwrap();
        let sender = sender.as_ref().expect("the server hands its sender to the factory");
        sender
            .send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(AUDIO_SAMPLE.to_vec(), 0)))
            .expect("the server receives its events");
        Ok(())
    }

    fn stop(&mut self) {}

    fn wave_confirm(&mut self, block_no: u8, _timestamp: u16) {
        self.probe.lock().unwrap().confirmed_blocks.push(block_no);
    }
}

/// Records the waves a client audio channel plays.
#[derive(Debug)]
struct AudioSink {
    probe: Arc<StdMutex<AudioProbe>>,
    dynamic: bool,
}

impl RdpsndClientHandler for AudioSink {
    fn get_formats(&self) -> &[AudioFormat] {
        &AUDIO_FORMATS
    }

    fn wave(&mut self, format: &AudioFormat, _ts: u32, data: std::borrow::Cow<'_, [u8]>) {
        assert_eq!(*format, AUDIO_FORMAT);
        let mut probe = self.probe.lock().unwrap();
        let waves = if self.dynamic {
            &mut probe.dvc_waves
        } else {
            &mut probe.static_waves
        };
        waves.push(data.into_owned());
    }

    fn set_volume(&mut self, _volume: VolumePdu) {}

    fn set_pitch(&mut self, _pitch: PitchPdu) {}

    fn close(&mut self) {}
}

#[tokio::test]
async fn rdpdr_static_channel_announces_a_drive_and_completes_an_unsupported_create() {
    let fixture = RdpdrFixtureFactory::new(RdpdrFixtureOperation::UnsupportedCreate);
    let fixture_state = fixture.state();

    client_server_with_connector(
        default_client_config(),
        vec![Box::new(fixture)],
        None,
        |connector| connector.with_static_channel(test_rdpdr_channel()),
        move |stage, _activation_factory, framed, display_tx, _echo_handle| {
            drive_rdpdr_until_complete(stage, framed, display_tx, fixture_state)
        },
    )
    .await;
}

// oracle: mutant `ironrdp-server` not passing its static channel message limit to its static channels, or dropping a
// refused message without ending the session.
#[tokio::test]
async fn the_server_refuses_a_static_channel_message_over_its_limit() {
    let fixture = RdpdrFixtureFactory::new(RdpdrFixtureOperation::UnsupportedCreate);
    let fixture_state = fixture.state();
    let ended_with = Arc::new(StdMutex::new(None));

    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: true,
        },
        None,
        default_client_config(),
        vec![Box::new(fixture)],
        TestServerOptions {
            // Below the client's first RDPDR message, its 12-byte announce reply.
            max_static_channel_message_size: Some(4),
            // Bounds the DRDYNVC static channel apart from the static limit, so that only RDPDR is over it.
            max_dynamic_channel_message_size: Some(1 << 20),
            connection_handler: Some(Box::new(RecordDisconnection(Arc::clone(&ended_with)))),
            ..Default::default()
        },
        |connector| connector.with_static_channel(test_rdpdr_channel()),
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut session_ended = false;
            while !session_ended && Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(150), framed.read_pdu()).await {
                    Ok(Ok((action, frame))) => {
                        for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                            if let ActiveStageOutput::ResponseFrame(frame) = output {
                                // The server may already have closed the connection.
                                let _ = framed.write_all(&frame).await;
                            }
                        }
                    }
                    Ok(Err(_)) => session_ended = true,
                    Err(_) => {}
                }
            }
            assert!(
                matches!(
                    fixture_state.lock().unwrap().phase,
                    RdpdrFixturePhase::AwaitClientAnnounce
                ),
                "the server took the client's oversized RDPDR message"
            );
            assert!(session_ended, "the session went on");
            poll_until(|| ended_with.lock().unwrap().is_some()).await;
            let Disconnection { length_error, error } = ended_with
                .lock()
                .unwrap()
                .clone()
                .expect("the server reported how the connection ended");
            assert_eq!(
                length_error,
                Some("static channel message exceeds configured maximum size"),
                "the session ended for another reason: {error}"
            );

            (stage, framed)
        },
    )
    .await;
}

/// How the server's last connection ended.
#[derive(Clone)]
struct Disconnection {
    /// The reason of the first invalid `length` field in the error's source chain.
    length_error: Option<&'static str>,
    /// The error's debug form, or empty without one.
    error: String,
}

/// Records how the server's last connection ended.
struct RecordDisconnection(Arc<StdMutex<Option<Disconnection>>>);

impl server::ConnectionHandler for RecordDisconnection {
    fn on_disconnected(
        &mut self,
        _peer: SocketAddr,
        _duration: Duration,
        error: Option<&server::ServerError>,
    ) -> server::PostConnectionAction {
        let chain = core::iter::successors(error.map(|error| -> &dyn core::error::Error { error }), |&error| {
            error.source()
        });
        let length_error =
            chain.into_iter().find_map(
                |error| match error.downcast_ref::<ironrdp_core::DecodeError>()?.kind() {
                    ironrdp_core::DecodeErrorKind::InvalidField {
                        field: "length",
                        reason,
                        ..
                    } => Some(*reason),
                    _ => None,
                },
            );
        *self.0.lock().unwrap() = Some(Disconnection {
            length_error,
            error: error.map(|error| format!("{error:?}")).unwrap_or_default(),
        });
        server::PostConnectionAction::Continue
    }
}

#[cfg(windows)]
#[tokio::test]
async fn rdpdr_static_channel_creates_a_file_with_the_windows_backend() {
    use std::fs;

    let root = test_directory("create");
    fs::create_dir_all(&root).expect("create redirected-drive root");
    let factory = ironrdp_rdpdr_native::WindowsRdpdrBackendFactory::new(
        ironrdp_rdpdr_native::RedirectedDrive::new(RDPDR_DEVICE_ID, "test", volume_root(&root), false)
            .expect("valid redirected drive"),
    );
    let fixture = RdpdrFixtureFactory::new(RdpdrFixtureOperation::CreateFile {
        path: volume_relative_path(&root, "created.txt"),
    });
    let fixture_state = fixture.state();
    let fixture_state_for_client = Arc::clone(&fixture_state);

    client_server_with_connector(
        default_client_config(),
        vec![Box::new(fixture)],
        None,
        move |connector| connector.with_static_channel(rdpdr_channel(&factory)),
        move |stage, _activation_factory, framed, display_tx, _echo_handle| {
            drive_rdpdr_until_complete(stage, framed, display_tx, fixture_state_for_client)
        },
    )
    .await;

    assert!(root.join("created.txt").is_file());
    fs::remove_dir_all(root).expect("remove redirected-drive root");
}

#[cfg(windows)]
#[tokio::test]
async fn rdpdr_static_channel_preserves_large_read_response_lengths() {
    use std::fs;

    let root = test_directory("read");
    fs::create_dir_all(&root).expect("create redirected-drive root");
    fs::write(
        root.join("fixture.bin"),
        vec![0xA5; usize::try_from(RDPDR_READ_LENGTH * 2).expect("read length fits usize")],
    )
    .expect("write redirected file");
    let factory = ironrdp_rdpdr_native::WindowsRdpdrBackendFactory::new(
        ironrdp_rdpdr_native::RedirectedDrive::new(RDPDR_DEVICE_ID, "test", volume_root(&root), false)
            .expect("valid redirected drive"),
    );
    let fixture = RdpdrFixtureFactory::new(RdpdrFixtureOperation::ReadFile {
        path: volume_relative_path(&root, "fixture.bin"),
        response_lengths: Vec::new(),
    });
    let fixture_state = fixture.state();
    let fixture_state_for_client = Arc::clone(&fixture_state);

    client_server_with_connector(
        default_client_config(),
        vec![Box::new(fixture)],
        None,
        move |connector| connector.with_static_channel(rdpdr_channel(&factory)),
        move |stage, _activation_factory, framed, display_tx, _echo_handle| {
            drive_rdpdr_until_complete(stage, framed, display_tx, fixture_state_for_client)
        },
    )
    .await;

    let state = fixture_state.lock().expect("fixture state");
    let RdpdrFixtureOperation::ReadFile { response_lengths, .. } = &state.operation else {
        unreachable!("read fixture remains configured for reads");
    };
    assert_eq!(response_lengths, &[RDPDR_READ_LENGTH, RDPDR_READ_LENGTH]);
    drop(state);
    fs::remove_dir_all(root).expect("remove redirected-drive root");
}

#[rstest::rstest]
// oracle: reference rustls/rustls@caa8b108a545:rustls/src/crypto/aws_lc_rs/mod.rs (DEFAULT_KX_GROUPS).
#[case::hybrid_peer(
    &[kx_group::SECP256R1, kx_group::SECP384R1, kx_group::X25519, kx_group::X25519MLKEM768],
    NamedGroup::X25519MLKEM768,
)]
// oracle: spec RFC 8446 §4.2.8 (the server selects a key exchange group the client supports).
#[case::classical_peer(&[kx_group::X25519], NamedGroup::X25519)]
#[tokio::test]
async fn tls_negotiates_the_expected_key_exchange(
    #[case] peer_groups: &[&'static dyn SupportedKxGroup],
    #[case] expected_group: NamedGroup,
) {
    use tokio_rustls::rustls;
    use tokio_rustls::rustls::pki_types::pem::PemObject as _;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let cert = CertificateDer::from_pem_slice(include_bytes!("certs/server-cert.pem")).expect("parse test certificate");
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("certs/server-key.pem")).expect("parse test private key");
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = peer_groups.to_vec();
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("configure TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("configure the test certificate");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let (client, server) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(ironrdp_tls::upgrade(client_io, "localhost"), acceptor.accept(server_io))
    })
    .await
    .expect("TLS handshake completes before the deadline");
    server.expect("complete server TLS handshake");
    let (client, _) = client.expect("complete client TLS handshake");
    let connection = client.get_ref().1;
    assert_eq!(connection.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
    assert_eq!(
        connection.negotiated_key_exchange_group().map(|group| group.name()),
        Some(expected_group)
    );
}

#[tokio::test]
async fn tls_validation_preserves_the_default_and_strict_is_explicit() {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind TLS test listener");
    let address = listener.local_addr().expect("TLS test listener address");

    // Every connection and handshake here waits on the network, so the test as a whole has a limit.
    tokio::time::timeout(SESSION_TIMEOUT, async move {
        let server = tokio::spawn(async move {
            for expected_success in [true, false, true] {
                let (stream, _) = listener.accept().await.expect("accept TLS test connection");
                let result = acceptor.accept(stream).await;
                assert_eq!(result.is_ok(), expected_success);
            }
        });

        let (tls_stream, _) = ironrdp_tls::upgrade(
            TcpStream::connect(address).await.expect("connect default TLS client"),
            "localhost",
        )
        .await
        .expect("default validation accepts the self-signed test certificate");
        drop(tls_stream);

        let strict_result = ironrdp_tls::upgrade_with_certificate_validation(
            TcpStream::connect(address).await.expect("connect strict TLS client"),
            "localhost",
            ironrdp_tls::CertificateValidation::Strict,
        )
        .await;
        assert!(
            strict_result.is_err(),
            "strict validation must reject the self-signed test certificate"
        );

        let callback_called = Arc::new(AtomicBool::new(false));
        let callback_called_for_callback = Arc::clone(&callback_called);
        let callback: ironrdp_tls::CertificateValidationCallback = Arc::new(move |certificate, server_name, reason| {
            callback_called_for_callback.store(true, Ordering::Relaxed);
            !certificate.is_empty() && server_name == "localhost" && !reason.is_empty()
        });
        let (tls_stream, _) = ironrdp_tls::upgrade_with_certificate_validation_callback(
            TcpStream::connect(address).await.expect("connect callback TLS client"),
            "localhost",
            callback,
        )
        .await
        .expect("TLS callback accepts the self-signed test certificate");
        drop(tls_stream);

        assert!(callback_called.load(Ordering::Relaxed));
        server.await.expect("TLS test server task");
    })
    .await
    .expect("the TLS clients and the server finished");
}

/// The display backend gets the handles the server writes, the same ones again
/// after a Deactivation-Reactivation Sequence, and a new connection gets its
/// own, back at their initial values whatever the previous connection left in
/// its handles.
#[tokio::test]
async fn each_connection_gets_its_own_display_context() {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (ctx_tx, mut ctx_rx) = mpsc::unbounded_channel();
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(RecordingDisplay {
            contexts: ctx_tx,
            updates: Arc::new(Mutex::new(display_rx)),
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    server.enable_autodetect();
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                server.run().await.unwrap();
            });

            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;

                let (mut stage, activation_factory, mut framed) =
                    connect_active_client(server_addr, default_client_config(), None).await;
                let first = ctx_rx.recv().await.expect("first connection's display context");
                // The pointer caches from the client's Pointer Capability Set: the IronRDP client
                // sends 32 entries for both.
                assert_eq!(first.pointer_cache_size, 32);
                assert_eq!(first.color_pointer_cache_size, 32);
                // oracle: spec MS-RDPBCGR 2.2.7.2.7 (LARGE_POINTER_FLAG_384x384 with a nonzero pointerCacheSize
                // allows pointers up to 384x384); the IronRDP client offers LARGE_POINTER_FLAG_96x96 and
                // LARGE_POINTER_FLAG_384x384 with a 32-entry pointer cache (ironrdp-connector connection_activation).
                assert_eq!(first.max_pointer_size, 384);

                // The client answers an RTT probe on its own, and the server
                // records the result on the handles it gave the display.
                ev.send(ServerEvent::AutoDetectRttRequest).unwrap();
                let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
                'probe: loop {
                    let (action, payload) = framed.read_pdu().await.expect("valid PDU");
                    for out in stage
                        .process(&mut image, action, &payload, None)
                        .expect("stage process")
                    {
                        if let ActiveStageOutput::ResponseFrame(frame) = out {
                            framed.write_all(&frame).await.expect("write RTT response");
                            break 'probe;
                        }
                    }
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    while first.autodetect.rtt.load(Ordering::Relaxed) == u32::MAX {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the RTT reaches the display's handle");

                // A resize deactivates and reactivates the same connection,
                // and the display is asked for its updates again.
                display_tx
                    .send(DisplayUpdate::Resize(DesktopSize {
                        width: 2048,
                        height: 2048,
                    }))
                    .unwrap();
                'deactivate: loop {
                    let (action, payload) = framed.read_pdu().await.expect("valid PDU");
                    for out in stage
                        .process(&mut image, action, &payload, None)
                        .expect("stage process")
                    {
                        if matches!(out, ActiveStageOutput::DeactivateAll) {
                            break 'deactivate;
                        }
                    }
                }
                run_reactivation(&mut stage, &activation_factory, &mut framed).await;
                let reactivated = ctx_rx.recv().await.expect("reactivated connection's display context");
                assert!(Arc::ptr_eq(&first.display_suppressed, &reactivated.display_suppressed));
                assert!(Arc::ptr_eq(&first.autodetect.rtt, &reactivated.autodetect.rtt));
                assert!(Arc::ptr_eq(
                    &first.autodetect.baseline_rtt,
                    &reactivated.autodetect.baseline_rtt
                ));
                assert!(Arc::ptr_eq(
                    &first.autodetect.bandwidth,
                    &reactivated.autodetect.bandwidth
                ));
                assert!(Arc::ptr_eq(
                    &first.autodetect.bandwidth_generation,
                    &reactivated.autodetect.bandwidth_generation
                ));

                // Leave every handle away from its initial value, as a
                // connection that ends minimized after a full measurement would.
                first.display_suppressed.store(true, Ordering::Relaxed);
                first.autodetect.bandwidth.store(50_000, Ordering::Relaxed);
                first.autodetect.bandwidth_generation.store(3, Ordering::Release);
                disconnect(stage, framed).await;

                let (stage, _, framed) = connect_active_client(server_addr, default_client_config(), None).await;
                let second = ctx_rx.recv().await.expect("second connection's display context");
                assert!(!Arc::ptr_eq(&first.display_suppressed, &second.display_suppressed));
                assert!(!Arc::ptr_eq(&first.autodetect.rtt, &second.autodetect.rtt));
                assert!(!Arc::ptr_eq(
                    &first.autodetect.baseline_rtt,
                    &second.autodetect.baseline_rtt
                ));
                assert!(!Arc::ptr_eq(&first.autodetect.bandwidth, &second.autodetect.bandwidth));
                assert!(!Arc::ptr_eq(
                    &first.autodetect.bandwidth_generation,
                    &second.autodetect.bandwidth_generation
                ));
                assert!(!second.display_suppressed.load(Ordering::Relaxed));
                assert_eq!(second.autodetect.rtt.load(Ordering::Relaxed), u32::MAX);
                assert_eq!(second.autodetect.baseline_rtt.load(Ordering::Relaxed), u32::MAX);
                assert_eq!(second.autodetect.bandwidth.load(Ordering::Relaxed), u32::MAX);
                assert_eq!(second.autodetect.bandwidth_generation.load(Ordering::Acquire), 0);
                disconnect(stage, framed).await;

                ev.send(ServerEvent::Quit("bye".into())).unwrap();
            });

            tokio::try_join!(server, client).expect("join");
        })
        .await;

    /// Hands every context it receives to the test, and draws whatever the
    /// test sends on `updates`.
    struct RecordingDisplay {
        contexts: UnboundedSender<DisplayContext>,
        updates: DisplayUpdatesRx,
    }

    #[async_trait::async_trait]
    impl RdpServerDisplay for RecordingDisplay {
        async fn size(&mut self) -> DesktopSize {
            DesktopSize {
                width: DESKTOP_WIDTH,
                height: DESKTOP_HEIGHT,
            }
        }

        async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
            self.contexts.send(ctx).expect("the test is still receiving");
            Ok(Box::new(TestDisplayUpdates {
                rx: Arc::clone(&self.updates),
            }))
        }
    }

    async fn disconnect(stage: ActiveStage, mut framed: Framed<TokioStream<TlsStream<TcpStream>>>) {
        for out in stage.graceful_shutdown().expect("shutdown") {
            if let ActiveStageOutput::ResponseFrame(frame) = out {
                framed.write_all(&frame).await.expect("write shutdown frame");
            }
        }
        while framed.read_pdu().await.is_ok() {}
    }
}

type DisplayUpdatesRx = Arc<Mutex<UnboundedReceiver<DisplayUpdate>>>;

struct TestDisplayUpdates {
    rx: DisplayUpdatesRx,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for TestDisplayUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        let mut rx = self.rx.lock().await;

        Ok(rx.recv().await)
    }
}

struct TestDisplay {
    rx: DisplayUpdatesRx,
    offers_display_control: bool,
}

#[async_trait::async_trait]
impl RdpServerDisplay for TestDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: DESKTOP_WIDTH,
            height: DESKTOP_HEIGHT,
        }
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(TestDisplayUpdates {
            rx: Arc::clone(&self.rx),
        }))
    }

    async fn offers_display_control(&mut self) -> bool {
        self.offers_display_control
    }
}

/// A [`TestDisplay`] that records the areas the server asks it to redraw.
struct RedrawRecorder {
    display: TestDisplay,
    areas: Arc<StdMutex<Vec<InclusiveRectangle>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for RedrawRecorder {
    async fn size(&mut self) -> DesktopSize {
        self.display.size().await
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.display.updates(ctx).await
    }

    async fn offers_display_control(&mut self) -> bool {
        self.display.offers_display_control().await
    }

    fn request_redraw(&mut self, area: InclusiveRectangle) {
        self.areas.lock().unwrap().push(area);
    }
}

/// Client-side dynamic channel that only records that the server created it.
struct StartRecorder {
    name: &'static str,
    started: Arc<AtomicBool>,
}

impl StartRecorder {
    fn new(name: &'static str, started: Arc<AtomicBool>) -> Self {
        Self { name, started }
    }
}

impl_as_any!(StartRecorder);

impl DvcProcessor for StartRecorder {
    fn channel_name(&self) -> &str {
        self.name
    }

    fn start(&mut self, _channel_id: u32) -> pdu::PduResult<Vec<DvcMessage>> {
        self.started.store(true, Ordering::Relaxed);
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> pdu::PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcClientProcessor for StartRecorder {}

struct TestInputHandler;
impl RdpServerInputHandler for TestInputHandler {
    fn keyboard(&mut self, _: KeyboardEvent) {}
    fn mouse(&mut self, _: MouseEvent) {}
}

#[derive(Debug)]
enum RdpdrFixtureOperation {
    UnsupportedCreate,
    #[cfg(windows)]
    CreateFile {
        path: String,
    },
    #[cfg(windows)]
    ReadFile {
        path: String,
        response_lengths: Vec<u32>,
    },
}

#[derive(Debug)]
enum RdpdrFixturePhase {
    AwaitClientAnnounce,
    AwaitClientName,
    AwaitClientCapabilities,
    AwaitDeviceAnnouncement,
    AwaitCreateCompletion,
    #[cfg(windows)]
    AwaitReadCreateCompletion,
    #[cfg(windows)]
    AwaitFirstReadCompletion {
        file_id: u32,
    },
    #[cfg(windows)]
    AwaitSecondReadCompletion,
    Complete,
}

#[derive(Debug)]
struct RdpdrFixtureState {
    phase: RdpdrFixturePhase,
    operation: RdpdrFixtureOperation,
    announced_device_id: Option<u32>,
    completion_status: Option<NtStatus>,
}

impl RdpdrFixtureState {
    fn new(operation: RdpdrFixtureOperation) -> Self {
        Self {
            phase: RdpdrFixturePhase::AwaitClientAnnounce,
            operation,
            announced_device_id: None,
            completion_status: None,
        }
    }

    fn start() -> Vec<SvcMessage> {
        vec![SvcMessage::from(RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR_12,
            client_id: RDPDR_CLIENT_ID,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        }))]
    }

    fn process(&mut self, payload: &[u8]) -> pdu::PduResult<Vec<SvcMessage>> {
        match self.phase {
            RdpdrFixturePhase::AwaitClientAnnounce => {
                self.phase = RdpdrFixturePhase::AwaitClientName;
                Ok(vec![server_capabilities()])
            }
            RdpdrFixturePhase::AwaitClientName => {
                self.phase = RdpdrFixturePhase::AwaitClientCapabilities;
                Ok(Vec::new())
            }
            RdpdrFixturePhase::AwaitClientCapabilities => {
                self.phase = RdpdrFixturePhase::AwaitDeviceAnnouncement;
                Ok(vec![
                    SvcMessage::from(RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                        version_major: VERSION_MAJOR,
                        version_minor: VERSION_MINOR_12,
                        client_id: RDPDR_CLIENT_ID,
                        kind: VersionAndIdPduKind::ServerClientIdConfirm,
                    })),
                    SvcMessage::from(RdpdrPdu::UserLoggedon),
                ])
            }
            RdpdrFixturePhase::AwaitDeviceAnnouncement => {
                assert_eq!(&payload[..4], &[0x72, 0x44, 0x41, 0x44]);
                let device_count = read_u32(payload, 4);
                if device_count == 0 {
                    assert_eq!(payload.len(), 8);
                    return Ok(Vec::new());
                }
                assert_eq!(device_count, 1);
                let device_id = read_u32(payload, 12);
                self.announced_device_id = Some(device_id);

                let mut messages = vec![SvcMessage::from(RdpdrPdu::ServerDeviceAnnounceResponse(
                    ServerDeviceAnnounceResponse {
                        device_id,
                        result_code: NtStatus::SUCCESS,
                    },
                ))];
                messages.extend(self.start_operation(device_id));
                Ok(messages)
            }
            RdpdrFixturePhase::AwaitCreateCompletion => {
                self.completion_status = Some(read_status(payload));
                self.phase = RdpdrFixturePhase::Complete;
                Ok(Vec::new())
            }
            #[cfg(windows)]
            RdpdrFixturePhase::AwaitReadCreateCompletion => {
                self.completion_status = Some(read_status(payload));
                let file_id = read_u32(payload, 16);
                self.phase = RdpdrFixturePhase::AwaitFirstReadCompletion { file_id };
                Ok(vec![read_request(
                    self.announced_device_id.expect("announced device"),
                    file_id,
                    RDPDR_COMPLETION_ID + 1,
                    0,
                )])
            }
            #[cfg(windows)]
            RdpdrFixturePhase::AwaitFirstReadCompletion { file_id } => {
                self.record_read_response(payload);
                self.phase = RdpdrFixturePhase::AwaitSecondReadCompletion;
                Ok(vec![read_request(
                    self.announced_device_id.expect("announced device"),
                    file_id,
                    RDPDR_COMPLETION_ID + 2,
                    u64::from(RDPDR_READ_LENGTH),
                )])
            }
            #[cfg(windows)]
            RdpdrFixturePhase::AwaitSecondReadCompletion => {
                self.record_read_response(payload);
                self.phase = RdpdrFixturePhase::Complete;
                Ok(Vec::new())
            }
            RdpdrFixturePhase::Complete => Ok(Vec::new()),
        }
    }

    fn start_operation(&mut self, device_id: u32) -> Vec<SvcMessage> {
        match &self.operation {
            RdpdrFixtureOperation::UnsupportedCreate => {
                self.phase = RdpdrFixturePhase::AwaitCreateCompletion;
                vec![create_request(device_id, "unsupported.txt", 1)]
            }
            #[cfg(windows)]
            RdpdrFixtureOperation::CreateFile { path } => {
                self.phase = RdpdrFixturePhase::AwaitCreateCompletion;
                vec![create_request(device_id, path, 2)]
            }
            #[cfg(windows)]
            RdpdrFixtureOperation::ReadFile { path, .. } => {
                self.phase = RdpdrFixturePhase::AwaitReadCreateCompletion;
                vec![create_request(device_id, path, 1)]
            }
        }
    }

    #[cfg(windows)]
    fn record_read_response(&mut self, payload: &[u8]) {
        self.completion_status = Some(read_status(payload));
        let RdpdrFixtureOperation::ReadFile { response_lengths, .. } = &mut self.operation else {
            unreachable!("only the read fixture receives read completions");
        };
        response_lengths.push(read_u32(payload, 16));
    }
}

#[derive(Debug)]
struct RdpdrFixtureFactory {
    state: Arc<StdMutex<RdpdrFixtureState>>,
}

impl RdpdrFixtureFactory {
    fn new(operation: RdpdrFixtureOperation) -> Self {
        Self {
            state: Arc::new(StdMutex::new(RdpdrFixtureState::new(operation))),
        }
    }

    fn state(&self) -> Arc<StdMutex<RdpdrFixtureState>> {
        Arc::clone(&self.state)
    }
}

impl StaticChannelFactory for RdpdrFixtureFactory {
    fn attach(&self, acceptor: &mut Acceptor) {
        acceptor.attach_static_channel(RdpdrFixture {
            state: Arc::clone(&self.state),
        });
    }
}

#[derive(Debug)]
struct RdpdrFixture {
    state: Arc<StdMutex<RdpdrFixtureState>>,
}

impl_as_any!(RdpdrFixture);

impl SvcProcessor for RdpdrFixture {
    fn channel_name(&self) -> gcc::ChannelName {
        Rdpdr::NAME
    }

    fn start(&mut self) -> pdu::PduResult<Vec<SvcMessage>> {
        Ok(RdpdrFixtureState::start())
    }

    fn process(&mut self, payload: &[u8]) -> pdu::PduResult<Vec<SvcMessage>> {
        self.state.lock().expect("fixture state").process(payload)
    }
}

impl SvcServerProcessor for RdpdrFixture {}

#[derive(Debug)]
struct UnsupportedRdpdrBackend;

impl_as_any!(UnsupportedRdpdrBackend);

impl RdpdrBackend for UnsupportedRdpdrBackend {
    fn handle_server_device_announce_response(&mut self, _: ServerDeviceAnnounceResponse) -> pdu::PduResult<()> {
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _: ironrdp_rdpdr::pdu::efs::DeviceControlRequest<ScardIoCtlCode>,
        _: ScardCall,
    ) -> pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> pdu::PduResult<Vec<SvcMessage>> {
        let ServerDriveIoRequest::ServerCreateDriveRequest(request) = req else {
            unreachable!("fixture only issues create requests");
        };
        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
            DeviceCreateResponse {
                device_io_reply: DeviceIoResponse::new(request.device_io_request, NtStatus::NOT_SUPPORTED),
                file_id: 0,
                information: ironrdp_rdpdr::pdu::efs::Information::file_superseded(),
            },
        ))])
    }
}

struct TestRdpdrBackendFactory;

impl RdpdrBackendFactory for TestRdpdrBackendFactory {
    fn build_rdpdr_backend(&self) -> ironrdp_rdpdr::RdpdrBackendFactoryResult<RdpdrBackendProduct> {
        Ok(RdpdrBackendProduct::new(
            Box::new(UnsupportedRdpdrBackend),
            vec![RdpdrDrive::new(RDPDR_DEVICE_ID, "test".to_owned())],
        ))
    }
}

fn test_rdpdr_channel() -> Rdpdr {
    rdpdr_channel(&TestRdpdrBackendFactory)
}

fn rdpdr_channel(factory: &dyn RdpdrBackendFactory) -> Rdpdr {
    let (backend, initial_drives) = factory.build_rdpdr_backend().expect("build RDPDR backend").into_parts();
    Rdpdr::new(backend, "IronRDP".to_owned())
        .with_drives(Some(initial_drives.into_iter().map(RdpdrDrive::into_parts).collect()))
}

fn server_capabilities() -> SvcMessage {
    let mut capabilities = Capabilities::new();
    capabilities.add_drive();
    SvcMessage::from(RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: capabilities.clone_inner(),
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    }))
}

fn create_request(device_id: u32, path: &str, create_disposition: u32) -> SvcMessage {
    let mut request = encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
        device_id,
        file_id: 0,
        completion_id: RDPDR_COMPLETION_ID,
        major_function: MajorFunction::Create,
        minor_function: MinorFunction::from(0),
    }))
    .expect("encode create request");
    let path = path
        .encode_utf16()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    request.extend_from_slice(&0xC000_0000u32.to_le_bytes()); // DesiredAccess
    request.extend_from_slice(&0u64.to_le_bytes()); // AllocationSize
    request.extend_from_slice(&0x80u32.to_le_bytes()); // FileAttributes
    request.extend_from_slice(&1u32.to_le_bytes()); // SharedAccess
    request.extend_from_slice(&create_disposition.to_le_bytes()); // CreateDisposition
    request.extend_from_slice(&0x40u32.to_le_bytes()); // CreateOptions
    request.extend_from_slice(&u32::try_from(path.len()).expect("path length fits u32").to_le_bytes());
    request.extend_from_slice(&path);
    SvcMessage::from(request)
}

#[cfg(windows)]
fn read_request(device_id: u32, file_id: u32, completion_id: u32, offset: u64) -> SvcMessage {
    let mut request = encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
        device_id,
        file_id,
        completion_id,
        major_function: MajorFunction::Read,
        minor_function: MinorFunction::from(0),
    }))
    .expect("encode read request");
    request.extend_from_slice(&RDPDR_READ_LENGTH.to_le_bytes());
    request.extend_from_slice(&offset.to_le_bytes());
    request.extend_from_slice(&[0; 20]);
    SvcMessage::from(request)
}

fn read_u32(payload: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        payload[offset..offset + 4]
            .try_into()
            .expect("RDPDR fixture received a complete response"),
    )
}

fn read_status(payload: &[u8]) -> NtStatus {
    NtStatus::from(read_u32(payload, 12))
}

async fn drive_rdpdr_until_complete(
    mut stage: ActiveStage,
    mut framed: Framed<TokioStream<TlsStream<TcpStream>>>,
    display_tx: UnboundedSender<DisplayUpdate>,
    fixture_state: Arc<StdMutex<RdpdrFixtureState>>,
) -> (ActiveStage, Framed<TokioStream<TlsStream<TcpStream>>>) {
    let _display_tx = display_tx;
    let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
    let deadline = Instant::now() + Duration::from_secs(10);

    while !matches!(
        fixture_state.lock().expect("fixture state").phase,
        RdpdrFixturePhase::Complete
    ) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "RDPDR fixture did not complete");
        let read_result = tokio::time::timeout(remaining.min(Duration::from_millis(250)), framed.read_pdu()).await;
        let Ok(frame_result) = read_result else {
            continue;
        };
        let (action, frame) = frame_result.expect("read RDPDR frame");
        let outputs = stage
            .process(&mut image, action, &frame, None)
            .expect("process RDPDR frame");
        for output in outputs {
            if let ActiveStageOutput::ResponseFrame(frame) = output {
                framed.write_all(&frame).await.expect("write RDPDR response");
            }
        }
        tokio::task::yield_now().await;
    }

    let rdpdr_state = fixture_state.lock().expect("fixture state");
    assert_eq!(rdpdr_state.announced_device_id, Some(RDPDR_DEVICE_ID));
    match &rdpdr_state.operation {
        RdpdrFixtureOperation::UnsupportedCreate => {
            assert_eq!(rdpdr_state.completion_status, Some(NtStatus::NOT_SUPPORTED));
        }
        #[cfg(windows)]
        RdpdrFixtureOperation::CreateFile { .. } | RdpdrFixtureOperation::ReadFile { .. } => {
            assert_eq!(rdpdr_state.completion_status, Some(NtStatus::SUCCESS));
        }
    }
    drop(rdpdr_state);
    (stage, framed)
}

#[cfg(windows)]
fn test_directory(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ironrdp-rdpdr-{name}-{}", uuid::Uuid::new_v4()))
}

#[cfg(windows)]
fn volume_root(path: &Path) -> &Path {
    path.ancestors().last().expect("test directory has a volume root")
}

#[cfg(windows)]
fn volume_relative_path(directory: &Path, file_name: &str) -> String {
    let relative = directory
        .strip_prefix(volume_root(directory))
        .expect("test directory is beneath its volume root");
    format!(r"\{}\{file_name}", relative.display()).replace('/', r"\")
}

async fn client_server<F, Fut>(client_config: connector::Config, clientfn: F)
where
    F: FnOnce(
            ActiveStage,
            connector::connection_activation::ConnectionActivationFactory,
            Framed<TokioStream<TlsStream<TcpStream>>>,
            UnboundedSender<DisplayUpdate>,
        ) -> Fut
        + 'static,
    Fut: Future<Output = (ActiveStage, Framed<TokioStream<TlsStream<TcpStream>>>)>,
{
    client_server_with_connector(
        client_config,
        Vec::new(),
        None,
        |connector| connector,
        move |stage, connection_activation, framed, display_tx, _echo_handle| {
            clientfn(stage, connection_activation, framed, display_tx)
        },
    )
    .await;
}

async fn client_server_with_connector<F, Fut, C>(
    client_config: connector::Config,
    static_channel_factories: Vec<Box<dyn StaticChannelFactory>>,
    server_udp_addr: Option<SocketAddr>,
    connector_factory: C,
    clientfn: F,
) where
    F: FnOnce(
            ActiveStage,
            connector::connection_activation::ConnectionActivationFactory,
            Framed<TokioStream<TlsStream<TcpStream>>>,
            UnboundedSender<DisplayUpdate>,
            server::EchoServerHandle,
        ) -> Fut
        + 'static,
    Fut: Future<Output = (ActiveStage, Framed<TokioStream<TlsStream<TcpStream>>>)>,
    C: FnOnce(connector::ClientConnector) -> connector::ClientConnector + 'static,
{
    client_server_impl(
        None,
        client_config,
        static_channel_factories,
        server_udp_addr,
        connector_factory,
        clientfn,
    )
    .await;
}

/// With `stale_events` set, the server is driven the way an embedder drives
/// it: the events are queued first, then one connection is served through
/// `run_connection`, with no `run()` idle loop in between to discard them.
async fn client_server_impl<F, Fut, C>(
    stale_events: Option<Vec<ServerEvent>>,
    client_config: connector::Config,
    static_channel_factories: Vec<Box<dyn StaticChannelFactory>>,
    server_udp_addr: Option<SocketAddr>,
    connector_factory: C,
    clientfn: F,
) where
    F: FnOnce(
            ActiveStage,
            connector::connection_activation::ConnectionActivationFactory,
            Framed<TokioStream<TlsStream<TcpStream>>>,
            UnboundedSender<DisplayUpdate>,
            server::EchoServerHandle,
        ) -> Fut
        + 'static,
    Fut: Future<Output = (ActiveStage, Framed<TokioStream<TlsStream<TcpStream>>>)>,
    C: FnOnce(connector::ClientConnector) -> connector::ClientConnector + 'static,
{
    client_server_with_display(
        |rx| TestDisplay {
            rx,
            offers_display_control: true,
        },
        stale_events,
        client_config,
        static_channel_factories,
        TestServerOptions {
            udp_addr: server_udp_addr,
            ..Default::default()
        },
        connector_factory,
        clientfn,
    )
    .await;
}

/// Server settings a test may change from the defaults.
#[derive(Default)]
struct TestServerOptions {
    udp_addr: Option<SocketAddr>,
    max_static_channel_message_size: Option<usize>,
    max_dynamic_channel_message_size: Option<usize>,
    connection_handler: Option<Box<dyn server::ConnectionHandler>>,
    gfx_factory: Option<Box<dyn GfxServerFactory>>,
    dynamic_channel_factory: Option<Box<dyn server::DynamicChannelFactory>>,
    usb_factory: Option<Box<dyn DeviceFactory>>,
    sound_factory: Option<Box<dyn SoundServerFactory>>,
    redraw_interval: Option<Duration>,
}

async fn client_server_with_display<D, DF, F, Fut, C>(
    display_factory: DF,
    stale_events: Option<Vec<ServerEvent>>,
    client_config: connector::Config,
    static_channel_factories: Vec<Box<dyn StaticChannelFactory>>,
    server_options: TestServerOptions,
    connector_factory: C,
    clientfn: F,
) where
    D: RdpServerDisplay + 'static,
    DF: FnOnce(DisplayUpdatesRx) -> D,
    F: FnOnce(
            ActiveStage,
            connector::connection_activation::ConnectionActivationFactory,
            Framed<TokioStream<TlsStream<TcpStream>>>,
            UnboundedSender<DisplayUpdate>,
            server::EchoServerHandle,
        ) -> Fut
        + 'static,
    Fut: Future<Output = (ActiveStage, Framed<TokioStream<TlsStream<TcpStream>>>)>,
    C: FnOnce(connector::ClientConnector) -> connector::ClientConnector + 'static,
{
    // FIXME(@CBenoit): If this is really necessary, we may consider a non-global way of registering the subscriber; otherwise it’s unnecessary to register that.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server_builder = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(display_factory(Arc::new(Mutex::new(display_rx))));
    for factory in static_channel_factories {
        server_builder = server_builder.with_static_channel_factory(factory);
    }
    if let Some(udp_addr) = server_options.udp_addr {
        server_builder = server_builder.with_udp_transport(udp_addr);
    }
    if let Some(max_message_size) = server_options.max_static_channel_message_size {
        server_builder = server_builder.with_max_static_channel_message_size(max_message_size);
    }
    if let Some(max_message_size) = server_options.max_dynamic_channel_message_size {
        server_builder = server_builder.with_max_dynamic_channel_message_size(max_message_size);
    }
    server_builder = server_builder.with_connection_handler(server_options.connection_handler);
    server_builder = server_builder.with_gfx_factory(server_options.gfx_factory);
    if let Some(factory) = server_options.dynamic_channel_factory {
        server_builder = server_builder.with_dynamic_channel_factory(factory);
    }
    server_builder = server_builder.with_usb_factory(server_options.usb_factory);
    server_builder = server_builder.with_sound_factory(server_options.sound_factory);
    let mut server = server_builder.build();
    if let Some(interval) = server_options.redraw_interval {
        server.enable_redraw_pacing(interval);
    }
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();
    let echo_handle = server.echo_handle().clone();

    let direct_listener = match stale_events {
        Some(events) => {
            for event in events {
                ev.send(event).unwrap();
            }
            Some(TcpListener::bind(("127.0.0.1", 0)).await.expect("bind listener"))
        }
        None => None,
    };
    let direct_addr = direct_listener
        .as_ref()
        .map(|listener| listener.local_addr().expect("listener address"));

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                match direct_listener {
                    Some(listener) => {
                        let (stream, _) = listener.accept().await.expect("accept connection");
                        Box::pin(server.run_connection(stream)).await.unwrap();
                    }
                    None => server.run().await.unwrap(),
                }
            });

            let client = tokio::task::spawn_local(async move {
                let server_addr = match direct_addr {
                    Some(addr) => addr,
                    None => local_addr_of(&ev).await,
                };
                let (upgraded_framed, connection_result) = connect_client(server_addr, |client_addr| {
                    connector_factory(connector::ClientConnector::new(client_config, client_addr))
                })
                .await;

                // Retain the connection activation factory so the client closure can drive its own
                // Deactivation-Reactivation Sequence.
                let activation_factory = connection_result.activation_factory;
                let active_stage = ActiveStageBuilder {
                    static_channels: connection_result.static_channels,
                    user_channel_id: connection_result.user_channel_id,
                    io_channel_id: connection_result.io_channel_id,
                    message_channel_id: connection_result.message_channel_id,
                    share_id: connection_result.share_id,
                    compression_type: connection_result.compression_type,
                    enable_server_pointer: connection_result.enable_server_pointer,
                    pointer_software_rendering: connection_result.pointer_software_rendering,
                }
                .build();
                let (active_stage, mut upgraded_framed) = clientfn(
                    active_stage,
                    activation_factory,
                    upgraded_framed,
                    display_tx,
                    echo_handle,
                )
                .await;
                let outputs = active_stage.graceful_shutdown().expect("shutdown");
                for out in outputs {
                    match out {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            upgraded_framed.write_all(&frame).await.expect("write frame");
                        }
                        _ => unimplemented!(),
                    }
                }

                // server should probably send TLS close_notify
                while let Ok(pdu) = upgraded_framed.read_pdu().await {
                    debug!(?pdu);
                }
                // Nothing is left to receive it when `run_connection` already returned.
                let _ = ev.send(ServerEvent::Quit("bye".into()));
            });

            tokio::time::timeout(SESSION_TIMEOUT, async { tokio::try_join!(server, client) })
                .await
                .expect("the client and server sessions ended")
                .expect("join");
        })
        .await;
}

/// A TLS server with display control and a UDP sideband, for the multitransport tests.
///
/// Returns the server, the UDP address it binds its sideband socket to, and the sender for its display updates.
/// The server binds that socket to the configured port, so the client has to know the port before the server reports
/// it.
fn multitransport_server(gfx: Option<TestGfxFactory>) -> (RdpServer, SocketAddr, UnboundedSender<DisplayUpdate>) {
    multitransport_server_with_sound(gfx.map(|gfx| -> Box<dyn GfxServerFactory> { Box::new(gfx) }), None)
}

/// [`multitransport_server`] with a sound factory.
fn multitransport_server_with_sound(
    gfx: Option<Box<dyn GfxServerFactory>>,
    sound: Option<Box<dyn SoundServerFactory>>,
) -> (RdpServer, SocketAddr, UnboundedSender<DisplayUpdate>) {
    let udp_port = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("pick a free UDP port")
        .port();
    let udp_addr: SocketAddr = ([127, 0, 0, 1], udp_port).into();

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_gfx_factory(gfx)
        .with_sound_factory(sound)
        .with_udp_transport(udp_addr)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    (server, udp_addr, display_tx)
}

/// Connects a client to `server_addr` and takes it through TLS, up to `connect_finalize`.
///
/// Returns what the finalize step needs: the upgrade marker, the connector, the framed TLS stream and the server's
/// public key.
async fn connect_to_finalize(
    server_addr: SocketAddr,
    config: connector::Config,
    egfx: Option<TestEgfxClient>,
) -> (
    ironrdp_async::Upgraded,
    connector::ClientConnector,
    Framed<TokioStream<TlsStream<TcpStream>>>,
    Vec<u8>,
) {
    connect_to_finalize_with(server_addr, config, |connector| match egfx {
        Some(egfx) => connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(egfx)),
        None => connector,
    })
    .await
}

/// [`connect_to_finalize`] with the channels `setup` joins the connector to.
async fn connect_to_finalize_with(
    server_addr: SocketAddr,
    config: connector::Config,
    setup: impl FnOnce(connector::ClientConnector) -> connector::ClientConnector,
) -> (
    ironrdp_async::Upgraded,
    connector::ClientConnector,
    Framed<TokioStream<TlsStream<TcpStream>>>,
    Vec<u8>,
) {
    let tcp_stream = TcpStream::connect(server_addr).await.expect("TCP connect");
    let client_addr = tcp_stream.local_addr().expect("local_addr");
    let mut connector = setup(connector::ClientConnector::new(config, client_addr));

    let mut framed = ironrdp_tokio::TokioFramed::new(tcp_stream);
    let should_upgrade = ironrdp_async::connect_begin(&mut framed, &mut connector)
        .await
        .expect("begin connection");
    let (upgraded_stream, tls_cert) = ironrdp_tls::upgrade_with_certificate_validation(
        framed.into_inner_no_leftover(),
        "localhost",
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
    )
    .await
    .expect("TLS upgrade");
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let framed = ironrdp_tokio::TokioFramed::new(upgraded_stream);
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
        .expect("extract server public key")
        .to_owned();
    (upgraded, connector, framed, server_public_key)
}

/// EGFX moves onto the UDP tunnel with Soft-Sync (MS-RDPEDYC 3.1.5.3), end to end.
///
/// The server sends the Soft-Sync Request when EGFX first has data to send, and
/// from then on every server message on that channel goes over the tunnel
/// (3.3.5.3.1): the batch that triggered the request, and the channel's reply to
/// a client message. The IronRDP client rejects TCP data for a channel it moved
/// to the tunnel, so any EGFX data sent over TCP after the request fails the test.
///
/// The client writes on the tunnel as soon as it has sent the Soft-Sync
/// Response, so its first tunnel data can reach the server before the response
/// does. The test forces that order and checks the server still processes it.
///
/// Soft-Sync has no tunnel type that moves a channel back to TCP (2.2.5.1),
/// and the tunnel lasts as long as the connection (MS-RDPEMT 1.3.3), so when
/// the tunnel closes under EGFX the server has to end the connection.
/// The client closes its end without a word, so the server learns of it from
/// the peer's silence, within the 16 seconds MS-RDPEUDP2 3.1.1.3 allows; the
/// ICMP error a datagram to the closed port may draw is not guaranteed, and
/// Windows drops some when many are due.
// oracle: spec MS-RDPEUDP2 §3.1.1.3 (an endpoint that receives no keepalive for 16 seconds terminates the connection)
#[tokio::test]
async fn egfx_moves_onto_the_udp_tunnel_with_soft_sync() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (caps_tx, mut caps_rx) = mpsc::unbounded_channel();
    let (mut server, udp_addr, _display_tx) = multitransport_server(Some(TestGfxFactory { caps_tx }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                server.run().await.unwrap();
            });

            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;
                let egfx = TestEgfxClient::default();
                let egfx_channel = Arc::clone(&egfx.channel_id);
                let egfx_received = Arc::clone(&egfx.received);
                let client_config = connector::Config {
                    support_dyn_vc_gfx_protocol: true,
                    multitransport_flags: Some(
                        gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
                            | gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
                    ),
                    ..default_client_config()
                };
                let (upgraded, connector, mut framed, server_public_key) =
                    connect_to_finalize(server_addr, client_config, Some(egfx)).await;

                let mut tunnel = None;
                let connection_result = ironrdp_async::connect_finalize_with_multitransport(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                    "localhost".into(),
                    server_public_key,
                    None,
                    async |request, soft_sync| {
                        assert!(soft_sync, "both peers advertised SOFT_SYNC_TCP_TO_UDP");
                        let mut bootstrap = ironrdp_rdpeudp_tokio::MultitransportBootstrap::new(request);
                        bootstrap
                            .connect(
                                udp_addr,
                                "localhost".into(),
                                ironrdp_rdpeudp::ConnectionConfig::default(),
                                ironrdp_rdpeudp_tokio::UdpTlsConfig::new("localhost".into()),
                            )
                            .await
                            .expect("UDP tunnel handshake");
                        tunnel = bootstrap.take_transport();
                        Ok(connector::MultitransportResult::Success)
                    },
                )
                .await
                .and_then(connector::ConnectionOutcome::into_connected)
                .expect("finalize connection");
                let mut tunnel = tunnel.expect("the server sent an Initiate Multitransport Request");

                let mut stage = ActiveStageBuilder {
                    static_channels: connection_result.static_channels,
                    user_channel_id: connection_result.user_channel_id,
                    io_channel_id: connection_result.io_channel_id,
                    message_channel_id: connection_result.message_channel_id,
                    share_id: connection_result.share_id,
                    compression_type: connection_result.compression_type,
                    enable_server_pointer: connection_result.enable_server_pointer,
                    pointer_software_rendering: connection_result.pointer_software_rendering,
                }
                .build();
                stage.enable_reliable_udp_dvc_tunnel().expect("DRDYNVC is present");
                let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

                // The client advertises its capabilities over TCP when the channel
                // opens, as a real client does; the server handler seeing them means
                // the server has the channel open too.
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        tokio::select! {
                            caps = caps_rx.recv() => {
                                caps.expect("capabilities reached the EGFX handler");
                                break;
                            }
                            pdu = framed.read_pdu() => {
                                let (action, frame) = pdu.expect("read PDU");
                                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                                        framed.write_all(&frame).await.expect("write response frame");
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .expect("the server opened the EGFX channel");
                let egfx_channel_id = egfx_channel
                    .lock()
                    .unwrap()
                    .expect("the client opened the EGFX channel");

                let batch = b"first egfx batch".to_vec();
                let messages = ironrdp_dvc::encode_dvc_messages(
                    egfx_channel_id,
                    vec![Box::new(RawDvcPayload(batch.clone()))],
                    ironrdp::svc::ChannelFlags::empty(),
                )
                .expect("encode EGFX batch");
                ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                    messages,
                }))
                .unwrap();

                // Process TCP until the Soft-Sync Request has moved the channel,
                // holding back the Soft-Sync Response it produced.
                let held_response = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let (action, frame) = framed.read_pdu().await.expect("read PDU");
                        let mut responses = Vec::new();
                        for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                            if let ActiveStageOutput::ResponseFrame(frame) = output {
                                responses.push(frame);
                            }
                        }
                        if stage.dvc_tunnel_for_channel(egfx_channel_id)
                            == Some(ironrdp_dvc::pdu::SoftSyncTunnelType::RELIABLE_UDP)
                        {
                            break responses;
                        }
                        for frame in responses {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                    }
                })
                .await
                .expect("the server sent a Soft-Sync Request for EGFX");

                // Client data on the tunnel that reaches the server ahead of the
                // Soft-Sync Response, and that the EGFX channel answers: a second
                // capabilities advertisement, which a client sends to reset its
                // decoder.
                let caps = ironrdp_dvc::pdu::DrdynvcClientPdu::Data(ironrdp_dvc::pdu::DrdynvcDataPdu::Data(
                    ironrdp_dvc::pdu::DataPdu::new(egfx_channel_id, encode_vec(&v8_capabilities()).unwrap()),
                ));
                tunnel
                    .send(encode_vec(&caps).unwrap())
                    .await
                    .expect("send on the tunnel");
                tokio::time::sleep(Duration::from_millis(200)).await;
                for frame in held_response {
                    framed.write_all(&frame).await.expect("write Soft-Sync Response");
                }

                // Over TCP, the confirmation of the first capabilities. Over the
                // tunnel, the triggering batch and the second confirmation.
                tokio::time::timeout(Duration::from_secs(10), async {
                    while egfx_received.lock().unwrap().len() < 3 {
                        tokio::select! {
                            payload = tunnel.recv() => {
                                let payload = payload.expect("tunnel open");
                                stage
                                    .process_dvc_tunnel(&mut image, ironrdp_dvc::pdu::SoftSyncTunnelType::RELIABLE_UDP, &payload)
                                    .expect("DVC data for the tunneled channel");
                            }
                            pdu = framed.read_pdu() => {
                                let (action, frame) = pdu.expect("read PDU");
                                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                                        framed.write_all(&frame).await.expect("write response frame");
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .expect("EGFX batch and capabilities reply arrived on the tunnel");
                assert_eq!(
                    egfx_received.lock().unwrap()[1],
                    batch,
                    "the batch that triggered the request goes over the tunnel"
                );

                tokio::time::timeout(Duration::from_secs(10), caps_rx.recv())
                    .await
                    .expect("the server processed the early tunnel data")
                    .expect("capabilities reached the EGFX handler");

                // With EGFX on the tunnel there is no way back to TCP, so the
                // server ends the connection when the tunnel closes. Graphics
                // still being sent may show the server the tunnel is gone at
                // once, through an ICMP error; otherwise the silence does,
                // after 16 seconds.
                drop(tunnel);
                let messages = ironrdp_dvc::encode_dvc_messages(
                    egfx_channel_id,
                    vec![Box::new(RawDvcPayload(b"after the tunnel closed".to_vec()))],
                    ironrdp::svc::ChannelFlags::empty(),
                )
                .expect("encode EGFX batch");
                ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                    messages,
                }))
                .unwrap();
                // The 16 seconds of silence, with room for a loaded machine.
                tokio::time::timeout(Duration::from_secs(20), async {
                    while let Ok(pdu) = framed.read_pdu().await {
                        debug!(?pdu);
                    }
                })
                .await
                .expect("the server ended the connection once the tunnel closed");
                ev.send(ServerEvent::Quit("bye".into())).unwrap();
            });

            tokio::try_join!(server, client).expect("join");
        })
        .await;
}

/// Audio moves onto the UDP tunnel in the same Soft-Sync request as EGFX, and a wave sent afterwards arrives over it.
///
/// With the dynamic audio transport, the server opens `AUDIO_PLAYBACK_DVC` next to the graphics channel.
/// The first wave goes over TCP, before any tunnel carries a channel.
/// The request that moves EGFX lists the audio channel too, and from then on the server sends its data over the tunnel.
/// The IronRDP client rejects TCP data for a channel it moved to the tunnel, so a wave sent over TCP after the request
/// fails the test.
/// The client's confirmation of the wave has to come back over the tunnel for the server to see it.
/// The wave carries a flow-control permit, which the server releases once it has written the wave to the tunnel.
// oracle: spec MS-RDPEDYC §3.3.5.3.1
#[tokio::test]
async fn audio_moves_onto_the_udp_tunnel_with_egfx() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let probe = Arc::new(StdMutex::new(AudioProbe::default()));
    let (caps_tx, mut caps_rx) = mpsc::unbounded_channel();
    let (mut server, udp_addr, _display_tx) = multitransport_server_with_sound(
        Some(Box::new(TestGfxFactory { caps_tx })),
        Some(Box::new(AudioSourceFactory {
            transport: RdpsndTransport::Dynamic,
            sender: Arc::new(StdMutex::new(None)),
            probe: Arc::clone(&probe),
        })),
    );
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                server.run().await.unwrap();
            });

            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;
                let egfx = TestEgfxClient::default();
                let egfx_channel = Arc::clone(&egfx.channel_id);
                let client_config = connector::Config {
                    support_dyn_vc_gfx_protocol: true,
                    audio_playback_mode: Some(connector::AudioPlaybackMode::Client),
                    multitransport_flags: Some(
                        gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
                            | gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
                    ),
                    ..default_client_config()
                };
                let sink_probe = Arc::clone(&probe);
                let (upgraded, connector, mut framed, server_public_key) =
                    connect_to_finalize_with(server_addr, client_config, move |connector| {
                        connector
                            .with_static_channel(Rdpsnd::new(Box::new(AudioSink {
                                probe: Arc::clone(&sink_probe),
                                dynamic: false,
                            })))
                            .with_static_channel(DrdynvcClient::new().with_dynamic_channel(egfx).with_dynamic_channel(
                                RdpsndDvc::new(Box::new(AudioSink {
                                    probe: sink_probe,
                                    dynamic: true,
                                })),
                            ))
                    })
                    .await;

                let mut tunnel = None;
                let connection_result = ironrdp_async::connect_finalize_with_multitransport(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                    "localhost".into(),
                    server_public_key,
                    None,
                    async |request, soft_sync| {
                        assert!(soft_sync, "both peers advertised SOFT_SYNC_TCP_TO_UDP");
                        let mut bootstrap = ironrdp_rdpeudp_tokio::MultitransportBootstrap::new(request);
                        bootstrap
                            .connect(
                                udp_addr,
                                "localhost".into(),
                                ironrdp_rdpeudp::ConnectionConfig::default(),
                                ironrdp_rdpeudp_tokio::UdpTlsConfig::new("localhost".into()),
                            )
                            .await
                            .expect("UDP tunnel handshake");
                        tunnel = bootstrap.take_transport();
                        Ok(connector::MultitransportResult::Success)
                    },
                )
                .await
                .and_then(connector::ConnectionOutcome::into_connected)
                .expect("finalize connection");
                let mut tunnel = tunnel.expect("the server sent an Initiate Multitransport Request");

                let mut stage = ActiveStageBuilder {
                    static_channels: connection_result.static_channels,
                    user_channel_id: connection_result.user_channel_id,
                    io_channel_id: connection_result.io_channel_id,
                    message_channel_id: connection_result.message_channel_id,
                    share_id: connection_result.share_id,
                    compression_type: connection_result.compression_type,
                    enable_server_pointer: connection_result.enable_server_pointer,
                    pointer_software_rendering: connection_result.pointer_software_rendering,
                }
                .build();
                stage.enable_reliable_udp_dvc_tunnel().expect("DRDYNVC is present");
                let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
                let reliable_udp = ironrdp_dvc::pdu::SoftSyncTunnelType::RELIABLE_UDP;

                // Both channels open, and the first wave played over TCP: nothing is on the tunnel yet.
                let mut caps_seen = false;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !(caps_seen && probe.lock().unwrap().dvc_waves.len() == 1) {
                        tokio::select! {
                            caps = caps_rx.recv(), if !caps_seen => {
                                caps.expect("capabilities reached the EGFX handler");
                                caps_seen = true;
                            }
                            pdu = framed.read_pdu() => {
                                let (action, frame) = pdu.expect("read PDU");
                                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                                        framed.write_all(&frame).await.expect("write response frame");
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .expect("the server opened both channels and sent the first wave");
                assert_eq!(probe.lock().unwrap().dvc_waves, [AUDIO_SAMPLE.to_vec()]);
                let egfx_channel_id = egfx_channel
                    .lock()
                    .unwrap()
                    .expect("the client opened the EGFX channel");

                ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                    messages: ironrdp_dvc::encode_dvc_messages(
                        egfx_channel_id,
                        vec![Box::new(RawDvcPayload(b"first egfx batch".to_vec()))],
                        ironrdp::svc::ChannelFlags::empty(),
                    )
                    .expect("encode EGFX batch"),
                }))
                .unwrap();

                // Process TCP until the Soft-Sync Request has moved the channels, holding back the response.
                let held_response = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let (action, frame) = framed.read_pdu().await.expect("read PDU");
                        let mut responses = Vec::new();
                        for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                            if let ActiveStageOutput::ResponseFrame(frame) = output {
                                responses.push(frame);
                            }
                        }
                        if stage.dvc_tunnel_for_channel(egfx_channel_id) == Some(reliable_udp) {
                            break responses;
                        }
                        for frame in responses {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                    }
                })
                .await
                .expect("the server sent a Soft-Sync Request");

                let tunneled: Vec<u32> = (0..32)
                    .filter(|id| stage.dvc_tunnel_for_channel(*id) == Some(reliable_udp))
                    .collect();
                assert_eq!(
                    tunneled.len(),
                    2,
                    "the request lists EGFX and the audio channel, and nothing else: {tunneled:?}"
                );
                assert!(tunneled.contains(&egfx_channel_id));
                for frame in held_response {
                    framed.write_all(&frame).await.expect("write Soft-Sync Response");
                }

                // The second wave: sent over the tunnel, played by the client, and confirmed back over the tunnel.
                // Its permit comes back once the server has written it to the tunnel.
                let permits = Arc::new(tokio::sync::Semaphore::new(1));
                ev.send(ServerEvent::RdpsndWithValidity {
                    message: RdpsndServerMessage::Wave(AUDIO_SAMPLE.to_vec(), 1),
                    permit: Some(Arc::clone(&permits).try_acquire_owned().unwrap()),
                    is_current: Box::new(|| true),
                })
                .unwrap();
                // oracle: spec MS-RDPEA §3.3.5.2.1.6 (a Wave Confirm tells the server the client consumed the sample)
                // The wait ends once the server has seen both confirms, and it panics if one never comes.
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        {
                            let probe = probe.lock().unwrap();
                            if probe.dvc_waves.len() == 2 && probe.confirmed_blocks.len() == 2 {
                                break;
                            }
                        }
                        tokio::select! {
                            // The server confirms on its own task, so the condition above is checked again soon.
                            () = tokio::time::sleep(Duration::from_millis(20)) => {}
                            payload = tunnel.recv() => {
                                let payload = payload.expect("tunnel open");
                                let (replies, _) = stage
                                    .process_dvc_tunnel(&mut image, reliable_udp, &payload)
                                    .expect("DVC data for a tunneled channel");
                                for reply in replies.messages() {
                                    let reply = reply.encode_unframed_pdu().expect("encode a tunnel reply");
                                    tunnel.send(reply).await.expect("send on the tunnel");
                                }
                            }
                            pdu = framed.read_pdu() => {
                                let (action, frame) = pdu.expect("read PDU");
                                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                                        framed.write_all(&frame).await.expect("write response frame");
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "the second wave arrived over the tunnel and the server saw it confirmed: {:?}",
                        probe.lock().unwrap()
                    )
                });
                assert_eq!(
                    probe.lock().unwrap().dvc_waves,
                    [AUDIO_SAMPLE.to_vec(), AUDIO_SAMPLE.to_vec()]
                );
                // oracle: mutant holding the flow-control permit after the tunnel write, so it never comes back.
                // The server handles the audio event and the confirm of its wave one after the other in one loop.
                // The probe's confirmed_blocks is written by the server's handler.
                // Seeing both confirms therefore means the permit, dropped right after the write, is already back.
                assert_eq!(permits.available_permits(), 1);

                // The first Quit disconnects this client, the second stops the idle server.
                ev.send(ServerEvent::Quit("bye".into())).unwrap();
                ev.send(ServerEvent::Quit("done".into())).unwrap();
            });

            tokio::try_join!(server, client).expect("join");
        })
        .await;
}

/// A Deactivate All ends the client loop, not the UDP accept the connection started.
///
/// The server sends a single Initiate Multitransport Request for each type of sideband channel ([MS-RDPBCGR] 3.3.5.15.1
/// "Sending the Initiate Multitransport Request PDU"), so a reactivation brings no second request, and the accept
/// started for the first one has to finish across it.
/// The client here answers the request at once and starts its UDP handshake only after the server has resized the
/// session, so the accept is still running when the first client loop ends.
/// The server then has to move EGFX onto the tunnel that the accept brings up.
/// A reactivation re-runs only the Capability Exchange and Connection Finalization phases (MS-RDPBCGR 1.3.1.3), and the
/// multitransport connection ends only when the main connection is disconnected (MS-RDPEMT 1.3.3), so the tunnel serves
/// the reactivated session as it would have served the first.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/d4042074-6c78-4b73-ae96-f042b79d220c
// oracle: spec MS-RDPBCGR §3.3.5.15.1 (a single Initiate Multitransport Request PDU for each type of sideband channel)
// oracle: spec MS-RDPBCGR §1.3.1.3 (a reactivation re-runs only the Capability Exchange and Connection Finalization phases)
// oracle: spec MS-RDPEMT §1.3.3 (the multitransport connection lasts until the main connection is disconnected)
#[tokio::test]
async fn a_reactivation_during_the_udp_handshake_keeps_the_udp_accept() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (caps_tx, mut caps_rx) = mpsc::unbounded_channel();
    let (mut server, udp_addr, display_tx) = multitransport_server(Some(TestGfxFactory { caps_tx }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        SESSION_TIMEOUT,
        local.run_until(Box::pin(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let egfx = TestEgfxClient::default();
            let egfx_channel = Arc::clone(&egfx.channel_id);
            let client_config = connector::Config {
                support_dyn_vc_gfx_protocol: true,
                multitransport_flags: Some(
                    gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
                ),
                ..default_client_config()
            };
            let (upgraded, connector, mut framed, server_public_key) =
                connect_to_finalize(server_addr, client_config, Some(egfx)).await;

            // The request is kept for later: The handshake starts only after the reactivation.
            let mut request = None;
            let connection_result = ironrdp_async::connect_finalize_with_multitransport(
                upgraded,
                connector,
                &mut framed,
                &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                "localhost".into(),
                server_public_key,
                None,
                async |pdu, soft_sync| {
                    assert!(soft_sync, "both peers advertised SOFT_SYNC_TCP_TO_UDP");
                    request = Some(pdu);
                    Ok(connector::MultitransportResult::Success)
                },
            )
            .await
            .and_then(connector::ConnectionOutcome::into_connected)
            .expect("finalize connection");
            let request = request.expect("the server sent an Initiate Multitransport Request");
            let activation_factory = connection_result.activation_factory;
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        caps = caps_rx.recv() => {
                            caps.expect("capabilities reached the EGFX handler");
                            break;
                        }
                        pdu = framed.read_pdu() => {
                            let (action, frame) = pdu.expect("read PDU");
                            for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                if let ActiveStageOutput::ResponseFrame(frame) = output {
                                    framed.write_all(&frame).await.expect("write response frame");
                                }
                            }
                        }
                    }
                }
            })
            .await
            .expect("the server opened the EGFX channel");
            let egfx_channel_id = egfx_channel
                .lock()
                .unwrap()
                .expect("the client opened the EGFX channel");

            display_tx
                .send(DisplayUpdate::Resize(DesktopSize {
                    width: 2048,
                    height: 2048,
                }))
                .unwrap();
            'deactivated: loop {
                let (action, frame) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                    .await
                    .expect("the server deactivated the session")
                    .expect("read PDU");
                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                        ActiveStageOutput::DeactivateAll => break 'deactivated,
                        _ => {}
                    }
                }
            }
            run_reactivation(&mut stage, &activation_factory, &mut framed).await;

            let mut bootstrap = ironrdp_rdpeudp_tokio::MultitransportBootstrap::new(request);
            bootstrap
                .connect(
                    udp_addr,
                    "localhost".into(),
                    ironrdp_rdpeudp::ConnectionConfig::default(),
                    ironrdp_rdpeudp_tokio::UdpTlsConfig::new("localhost".into()),
                )
                .await
                .expect("UDP tunnel handshake");
            let tunnel = bootstrap.take_transport().expect("the UDP tunnel is up");
            stage.enable_reliable_udp_dvc_tunnel().expect("DRDYNVC is present");

            // The server takes the transport from the accept in its own time, so a batch is sent until one moves the
            // channel.
            // A batch sent before goes over TCP and doesn't stop a later one from asking to move.
            let mut resend = tokio::time::interval(Duration::from_millis(100));
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        _ = resend.tick() => {
                            let messages = ironrdp_dvc::encode_dvc_messages(
                                egfx_channel_id,
                                vec![Box::new(RawDvcPayload(b"egfx batch".to_vec()))],
                                ironrdp::svc::ChannelFlags::empty(),
                            )
                            .expect("encode EGFX batch");
                            ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                                messages,
                            }))
                            .unwrap();
                        }
                        pdu = framed.read_pdu() => {
                            let (action, frame) = pdu.expect("read PDU");
                            for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                if let ActiveStageOutput::ResponseFrame(frame) = output {
                                    framed.write_all(&frame).await.expect("write response frame");
                                }
                            }
                            if stage.dvc_tunnel_for_channel(egfx_channel_id)
                                == Some(ironrdp_dvc::pdu::SoftSyncTunnelType::RELIABLE_UDP)
                            {
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .expect("the server moved EGFX onto the UDP tunnel after the reactivation");

            drop(tunnel);
            drop(framed);
            server_task.abort();
        })),
    )
    .await
    .expect("the client and server sessions ended");
}

/// A client that tried to bring UDP up and then failed reports it with an Initiate Multitransport Response, and
/// without Soft-Sync it sends none while it is still trying (MS-RDPBCGR 3.2.5.15.1).
/// The failure can therefore arrive after a reactivation, and it has to stop the accept that the reactivation kept.
/// The accept binds its own socket on the server's UDP port, so the test sees it running while that port can't be
/// bound, and sees it stopped once the port can be bound again well before `UDP_ACCEPT_TIMEOUT`.
// oracle: spec MS-RDPBCGR §3.2.5.15.1 (without Soft-Sync, the response is sent if the client can't create the sideband channel)
// oracle: spec MS-RDPBCGR §3.2.5.15.2 (a failure response means the client won't create a sideband channel)
#[tokio::test]
async fn a_failure_after_a_reactivation_stops_the_udp_accept() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (mut server, udp_addr, display_tx) = multitransport_server(None);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        SESSION_TIMEOUT,
        local.run_until(Box::pin(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let client_config = connector::Config {
                multitransport_flags: Some(gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR),
                ..default_client_config()
            };
            let (upgraded, connector, mut framed, server_public_key) =
                connect_to_finalize(server_addr, client_config, None).await;

            // A success without Soft-Sync sends no response, as for a client that is still bringing UDP up.
            let mut request_id = None;
            let connection_result = ironrdp_async::connect_finalize_with_multitransport(
                upgraded,
                connector,
                &mut framed,
                &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                "localhost".into(),
                server_public_key,
                None,
                async |pdu, soft_sync| {
                    assert!(!soft_sync, "the client didn't advertise SOFT_SYNC_TCP_TO_UDP");
                    request_id = Some(pdu.request_id);
                    Ok(connector::MultitransportResult::Success)
                },
            )
            .await
            .and_then(connector::ConnectionOutcome::into_connected)
            .expect("finalize connection");
            let request_id = request_id.expect("the server sent an Initiate Multitransport Request");
            let activation_factory = connection_result.activation_factory;
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            display_tx
                .send(DisplayUpdate::Resize(DesktopSize {
                    width: 2048,
                    height: 2048,
                }))
                .unwrap();
            'deactivated: loop {
                let (action, frame) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                    .await
                    .expect("the server deactivated the session")
                    .expect("read PDU");
                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                        ActiveStageOutput::DeactivateAll => break 'deactivated,
                        _ => {}
                    }
                }
            }
            run_reactivation(&mut stage, &activation_factory, &mut framed).await;

            let held = std::net::UdpSocket::bind(udp_addr).expect_err("the accept still holds the UDP port");
            assert_eq!(held.kind(), std::io::ErrorKind::AddrInUse);

            let response = stage
                .encode_multitransport_response(&pdu::rdp::multitransport::MultitransportResponsePdu::abort(request_id))
                .expect("encode the failure response");
            framed.write_all(&response).await.expect("write the failure response");

            // The server reads the response in its client loop, so the client keeps answering until the port is free.
            // oracle: mutant a reactivation that leaves the abort handle unset, so a later failure leaves the accept holding the port
            let mut retry = tokio::time::interval(Duration::from_millis(50));
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        _ = retry.tick() => {
                            if std::net::UdpSocket::bind(udp_addr).is_ok() {
                                break;
                            }
                        }
                        pdu = framed.read_pdu() => {
                            let (action, frame) = pdu.expect("read PDU");
                            for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                                if let ActiveStageOutput::ResponseFrame(frame) = output {
                                    framed.write_all(&frame).await.expect("write response frame");
                                }
                            }
                        }
                    }
                }
            })
            .await
            .expect("the failure response stopped the UDP accept");

            drop(framed);
            server_task.abort();
        })),
    )
    .await
    .expect("the client and server sessions ended");
}

/// An `ironrdp-client` session whose UDP path is in the hands of the test.
///
/// A proxy ends the client's TLS and passes its PDUs on, so the test can see the client's Initiate Multitransport
/// Response and hold the server's request back.
struct UdpSetupSession {
    pipelines: Arc<StdMutex<Vec<ironrdp_server::GfxServerHandle>>>,
    events: UnboundedSender<ServerEvent>,
    /// Whether the server's Initiate Multitransport Request may go through to the client.
    pass_request: tokio::sync::watch::Sender<bool>,
    /// What the client sent on TCP that the tests care about, in order.
    client_pdus: UnboundedReceiver<ClientPdu>,
    /// The UDP socket at the address the client connected to. Nothing answers on it by itself.
    udp: tokio::net::UdpSocket,
    /// Where the server accepts the UDP transport.
    udp_server: SocketAddr,
    input: ironrdp_client::rdp::RdpInputSender,
    output: ironrdp_client::output_channel::OutputEventReceiver,
    client: tokio::task::JoinHandle<()>,
}

#[derive(Debug, PartialEq, Eq)]
enum ClientPdu {
    Input,
    MultitransportResponse(u32),
    SoftSyncResponse,
}

#[expect(clippy::panic, reason = "a session that ends early fails the test")]
impl UdpSetupSession {
    async fn connected(&mut self) {
        use ironrdp_client::rdp::RdpOutputEvent;

        loop {
            match self.output.recv().await.expect("the client is running") {
                RdpOutputEvent::Connected => break,
                RdpOutputEvent::ConnectionFailure(error) => panic!("connection failed: {error:?}"),
                _ => {}
            }
        }
    }

    /// Waits for the client's first datagram, and returns the address it came from.
    async fn udp_attempt(&self) -> SocketAddr {
        self.udp.peek_from(&mut [0; 2048]).await.expect("the client's SYN").1
    }

    fn press_key(&self) {
        use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};

        self.input
            .try_send(ironrdp_client::rdp::RdpInputEvent::FastPath(
                [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e)]
                    .into_iter()
                    .collect(),
            ))
            .expect("the input queue has room");
    }

    /// Resizes the server's graphics output, which the client reports as its new desktop size.
    fn reset_graphics(&self, width: u16, height: u16) {
        let messages = {
            let handle = Arc::clone(&self.pipelines.lock().unwrap()[0]);
            let mut gfx = handle.lock().unwrap();
            gfx.resize(width, height);
            ironrdp_dvc::encode_dvc_messages(
                gfx.channel_id().unwrap(),
                gfx.drain_output(),
                ironrdp_svc::ChannelFlags::empty(),
            )
            .unwrap()
        };
        self.events
            .send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                messages,
            }))
            .unwrap();
    }

    async fn graphics_ready(&self) {
        while !self
            .pipelines
            .lock()
            .unwrap()
            .first()
            .is_some_and(|pipeline| pipeline.lock().unwrap().is_ready())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits until the client reports a desktop of this size.
    async fn desktop_size(&mut self, expected: (u16, u16)) {
        use ironrdp_client::rdp::RdpOutputEvent;

        loop {
            match self.output.recv().await.expect("the client is running") {
                RdpOutputEvent::DesktopSize(size) if (size.width, size.height) == expected => break,
                RdpOutputEvent::Terminated(result) => panic!("unexpected termination: {result:?}"),
                _ => {}
            }
        }
    }
}

async fn with_udp_setup_session<F, Fut>(body: F)
where
    F: FnOnce(UdpSetupSession) -> Fut,
    Fut: Future<Output = ()>,
{
    use ironrdp::pdu::mcs::McsMessage;
    use ironrdp::pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu};
    use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination};
    use ironrdp_client::rdp::RdpClient;
    use ironrdp_dvc::pdu::DrdynvcClientPdu;
    use tokio::io::AsyncWriteExt as _;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let pipelines = Arc::new(StdMutex::new(Vec::new()));
    let (mut server, udp_server, display_tx) = multitransport_server_with_sound(
        Some(Box::new(WindowGfxFactory {
            handles: Arc::clone(&pipelines),
        })),
        None,
    );
    let events = server.event_sender().clone();
    let acceptor = test_tls_identity().make_acceptor().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let udp = tokio::net::UdpSocket::bind(address).await.unwrap();
    let (pass_request, mut request_passes) = tokio::sync::watch::channel(false);
    let pass_request_now = pass_request.subscribe();
    let (client_pdu_tx, client_pdus) = mpsc::unbounded_channel();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let _display_tx = display_tx;
        let (server_stream, proxy_stream) = tokio::io::duplex(1024 * 1024);
        let server_task = tokio::task::spawn_local(async move {
            let _ = server
                .run_connection_with(server_stream, server::TransportTls::AlreadyDone)
                .await;
        });
        let proxy_task = tokio::task::spawn_local(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut client = ironrdp_tokio::TokioFramed::new(stream);
            let mut server = ironrdp_tokio::TokioFramed::new(proxy_stream);
            let (_, request) = client.read_pdu().await.unwrap();
            server.write_all(&request).await.unwrap();
            let (_, response) = server.read_pdu().await.unwrap();
            client.write_all(&response).await.unwrap();

            let client = acceptor.accept(client.into_inner_no_leftover()).await.unwrap();
            let (client_read, mut client_write) = tokio::io::split(client);
            let (server_read, mut server_write) = tokio::io::split(server.into_inner_no_leftover());
            let mut client = ironrdp_tokio::TokioFramed::new(client_read);
            let mut server = ironrdp_tokio::TokioFramed::new(server_read);
            let mut held_request = None;
            let mut message_channel = None;
            loop {
                tokio::select! {
                    frame = client.read_pdu() => {
                        let Ok((action, frame)) = frame else { break };
                        if action == pdu::Action::FastPath {
                            let _ = client_pdu_tx.send(ClientPdu::Input);
                        } else if let Ok(X224(McsMessage::SendDataRequest(data))) = decode(&frame)
                            && Some(data.channel_id) == message_channel
                            && let Ok(response) = decode::<MultitransportResponsePdu>(&data.user_data)
                        {
                            let _ = client_pdu_tx.send(ClientPdu::MultitransportResponse(response.hr_response));
                        } else if let Ok(X224(McsMessage::SendDataRequest(data))) = decode(&frame)
                            && let Some(pdu) = data.user_data.get(8 /* CHANNEL_PDU_HEADER */..)
                            && let Ok(DrdynvcClientPdu::SoftSyncResponse(_)) = decode(pdu)
                        {
                            let _ = client_pdu_tx.send(ClientPdu::SoftSyncResponse);
                        }
                        server_write.write_all(&frame).await.unwrap();
                    }
                    frame = server.read_pdu() => {
                        let Ok((_, frame)) = frame else { break };
                        if let Ok(X224(McsMessage::SendDataIndication(data))) = decode(&frame)
                            && decode::<MultitransportRequestPdu>(&data.user_data).is_ok()
                        {
                            message_channel = Some(data.channel_id);
                            if !*pass_request_now.borrow() {
                                held_request = Some(frame);
                                continue;
                            }
                        }
                        if client_write.write_all(&frame).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) = request_passes.wait_for(|passes| *passes), if held_request.is_some() => {
                        client_write.write_all(&held_request.take().unwrap()).await.unwrap();
                    }
                }
            }
        });

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", address.port()))
            .with_username(USERNAME)
            .with_password(PASSWORD)
            .with_credssp(false)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_client_name("client")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_clipboard(ClipboardType::Disable)
            .with_graphics_pipeline(true)
            .with_udp_transport(true)
            .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .build()
            .unwrap();
        let (output_tx, output) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client = tokio::task::spawn_local(client.run());
        tokio::time::timeout(
            SESSION_TIMEOUT,
            body(UdpSetupSession {
                pipelines,
                events,
                pass_request,
                client_pdus,
                udp,
                udp_server,
                input: input.clone(),
                output,
                client,
            }),
        )
        .await
        .expect("the scenario finishes in time");
        input.request_close();
        server_task.abort();
        proxy_task.abort();
    }))
    .await;
}

/// A network that drops UDP must not keep the user waiting for a session that is ready on TCP.
/// The client reports the failure once it knows, and the session goes on.
// oracle: spec MS-RDPBCGR §1.3.1.1 (the sideband connection is created out of band)
// oracle: spec MS-RDPBCGR §3.2.5.15.1 (with Soft-Sync, the response is sent whether the setup succeeded or failed)
#[tokio::test]
async fn a_silent_udp_path_does_not_hold_the_session_back() {
    with_udp_setup_session(|mut session| async move {
        session.pass_request.send_replace(true);
        session.connected().await;
        session.press_key();
        assert_eq!(session.client_pdus.recv().await, Some(ClientPdu::Input));
        assert_eq!(
            session.client_pdus.recv().await,
            Some(ClientPdu::MultitransportResponse(
                pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT
            ))
        );

        session.graphics_ready().await;
        session.reset_graphics(1200, 800);
        session.desktop_size((1200, 800)).await;
        session.press_key();
        assert_eq!(session.client_pdus.recv().await, Some(ClientPdu::Input));
    })
    .await;
}

/// A server may ask for UDP while the session is in use, which must not freeze it until the setup ends.
// oracle: mutant a session loop that waits for the UDP setup before it reads input again
#[tokio::test]
async fn a_multitransport_request_during_the_session_does_not_freeze_it() {
    with_udp_setup_session(|mut session| async move {
        session.connected().await;
        session.graphics_ready().await;
        session.pass_request.send_replace(true);
        session.udp_attempt().await;

        session.press_key();
        assert_eq!(session.client_pdus.recv().await, Some(ClientPdu::Input));
        session.reset_graphics(1200, 800);
        session.desktop_size((1200, 800)).await;
        assert_eq!(
            session.client_pdus.recv().await,
            Some(ClientPdu::MultitransportResponse(
                pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT
            ))
        );
    })
    .await;
}

/// Graphics that started on TCP move to a tunnel that comes up during the session.
// oracle: spec MS-RDPEDYC §3.1.5.3 (Soft-Sync follows a successful Initiate Multitransport Response)
#[tokio::test]
async fn graphics_move_to_a_udp_tunnel_that_comes_up_during_the_session() {
    with_udp_setup_session(|mut session| async move {
        session.pass_request.send_replace(true);
        session.connected().await;
        session.graphics_ready().await;
        session.reset_graphics(1200, 800);
        session.desktop_size((1200, 800)).await;

        // The path opens: pass datagrams between the client and the server from now on.
        let client_address = session.udp_attempt().await;
        let (udp, udp_server) = (session.udp, session.udp_server);
        let relay = tokio::task::spawn_local(async move {
            let upstream = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            upstream.connect(udp_server).await.unwrap();
            let (mut from_client, mut from_server) = ([0; 2048], [0; 2048]);
            loop {
                tokio::select! {
                    Ok((length, _)) = udp.recv_from(&mut from_client) => {
                        let _ = upstream.send(&from_client[..length]).await;
                    }
                    Ok(length) = upstream.recv(&mut from_server) => {
                        let _ = udp.send_to(&from_server[..length], client_address).await;
                    }
                }
            }
        });
        session.udp = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        assert_eq!(
            session.client_pdus.recv().await,
            Some(ClientPdu::MultitransportResponse(
                pdu::rdp::multitransport::MultitransportResponsePdu::S_OK
            ))
        );

        // The server takes the transport from the accept in its own time, and moves the channel with the next graphics.
        let mut width = 1200;
        loop {
            width += 8;
            session.reset_graphics(width, 800);
            session.desktop_size((width, 800)).await;
            if let Ok(pdu) = session.client_pdus.try_recv() {
                assert_eq!(pdu, ClientPdu::SoftSyncResponse);
                break;
            }
        }
        session.reset_graphics(1600, 900);
        session.desktop_size((1600, 900)).await;
        relay.abort();
    })
    .await;
}

/// Closing the session while the UDP setup runs ends both at once.
// oracle: spec MS-RDPEMT §1.3.3 (the multitransport connection ends with the main connection)
#[tokio::test]
async fn closing_the_session_stops_the_udp_setup() {
    with_udp_setup_session(|mut session| async move {
        session.pass_request.send_replace(true);
        session.connected().await;
        // The client binds all addresses, and Windows only refuses the port to a socket that does the same.
        let client_address = (Ipv4Addr::UNSPECIFIED, session.udp_attempt().await.port());
        let held = std::net::UdpSocket::bind(client_address).expect_err("the setup holds its socket");
        assert_eq!(held.kind(), std::io::ErrorKind::AddrInUse);

        session.input.request_close();
        session.client.await.unwrap();
        std::net::UdpSocket::bind(client_address).expect("the setup released its socket");
        assert_eq!(session.client_pdus.recv().await, None, "the client gave no result");
    })
    .await;
}

/// The client's core Frame Acknowledge capability (MS-RDPRFX 2.2.1.3) is defined
/// for surface-command frames; by default it does not cap the EGFX window, at
/// activation or after a reactivation.
// oracle: spec MS-RDPRFX §2.2.1.3 (TS_FRAME_ACKNOWLEDGE_CAPABILITYSET is for TS_FRAME_ACKNOWLEDGE_PDU)
// oracle: spec MS-RDPEGFX §2.2.2.13 (EGFX frames are acknowledged with RDPGFX_FRAME_ACKNOWLEDGE_PDU)
// oracle: regression #2237
#[tokio::test]
async fn core_frame_ack_capability_does_not_cap_the_egfx_window_by_default() {
    assert_eq!(Box::pin(egfx_windows(None)).await, (30, 30));
}

// oracle: reference crates/ironrdp-connector/src/connection_activation.rs (max_unacknowledged_frame_count 20, FIXME(#447))
// oracle: mutant the option to apply the core Frame Acknowledge capability to EGFX has no effect, or is not applied again after a reactivation
#[tokio::test]
async fn core_frame_ack_capability_caps_the_egfx_window_when_enabled() {
    // The IronRDP client advertises maxUnacknowledgedFrameCount 20 with a bitmap
    // codec: `ironrdp-connector` `connection_activation.rs`, a temporary value
    // under FIXME(#447). Update this test when that value changes.
    assert_eq!(Box::pin(egfx_windows(Some(true))).await, (20, 20));
}

/// Connects a client that advertises EGFX and a bitmap codec to a server whose
/// EGFX window is 30, and returns the window once the EGFX channel is created,
/// then again after a Deactivation-Reactivation Sequence (a display resize).
/// Before the reactivation the window is set to a stale value, so the second
/// result shows what the reactivation applied. `core_frame_ack_limit` is passed
/// to the builder when given; `None` keeps the library default.
async fn egfx_windows(core_frame_ack_limit: Option<bool>) -> (u32, u32) {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let handles = Arc::new(StdMutex::new(Vec::new()));
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let builder = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_gfx_factory(Some(Box::new(WindowGfxFactory {
            handles: Arc::clone(&handles),
        })));
    let mut server = match core_frame_ack_limit {
        Some(enabled) => builder.with_egfx_core_frame_ack_limit(enabled),
        None => builder,
    }
    .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let client_config = connector::Config {
        support_dyn_vc_gfx_protocol: true,
        bitmap: Some(connector::BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs: pdu::rdp::capability_sets::client_codecs_capabilities(&["remotefx:on"]).expect("codecs"),
            drawing_orders: false,
        }),
        ..default_client_config()
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(Box::pin(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let egfx = TestEgfxClient::default();
            let egfx_channel = Arc::clone(&egfx.channel_id);
            let (mut framed, connection_result) = connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(client_config, client_addr)
                    .with_static_channel(DrdynvcClient::new().with_dynamic_channel(egfx))
            })
            .await;
            let activation_factory = connection_result.activation_factory;
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            // The server applies the window at activation, before it creates the
            // EGFX channel.
            let deadline = Instant::now() + Duration::from_secs(10);
            while egfx_channel.lock().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the server did not create the EGFX channel");
                let Ok(read) = tokio::time::timeout(Duration::from_millis(150), framed.read_pdu()).await else {
                    continue;
                };
                let (action, frame) = read.expect("read PDU");
                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                        framed.write_all(&frame).await.expect("write response frame");
                    }
                }
            }

            let pipeline = || Arc::clone(handles.lock().unwrap().last().expect("an EGFX pipeline"));
            let first = pipeline().lock().unwrap().max_frames_in_flight();

            pipeline()
                .lock()
                .unwrap()
                .set_client_frame_ack_limit(NonZeroU32::new(1));
            display_tx
                .send(DisplayUpdate::Resize(DesktopSize {
                    width: 2048,
                    height: 2048,
                }))
                .unwrap();
            'deactivated: loop {
                let (action, frame) = tokio::time::timeout(Duration::from_secs(10), framed.read_pdu())
                    .await
                    .expect("the server deactivated the session")
                    .expect("read PDU");
                for output in stage.process(&mut image, action, &frame, None).expect("stage process") {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed.write_all(&frame).await.expect("write response frame");
                        }
                        ActiveStageOutput::DeactivateAll => break 'deactivated,
                        _ => {}
                    }
                }
            }
            run_reactivation(&mut stage, &activation_factory, &mut framed).await;

            // The server applies the window when it accepts the reactivated
            // client, after the client's side of the sequence completes.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut second = pipeline().lock().unwrap().max_frames_in_flight();
            while second != first && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
                second = pipeline().lock().unwrap().max_frames_in_flight();
            }

            drop(framed);
            server_task.abort();
            (first, second)
        }))
        .await
}

/// EGFX factory that keeps each pipeline it builds, with a window of 30 frames.
struct WindowGfxFactory {
    handles: Arc<StdMutex<Vec<ironrdp_server::GfxServerHandle>>>,
}

impl ServerEventSender for WindowGfxFactory {
    fn set_sender(&mut self, _sender: UnboundedSender<ServerEvent>) {}
}

impl GfxServerFactory for WindowGfxFactory {
    fn build_gfx_handler(&self, _: GfxContext) -> Box<dyn ironrdp_egfx::server::GraphicsPipelineHandler> {
        Box::new(TestGfxHandler {
            caps_tx: mpsc::unbounded_channel().0,
        })
    }

    fn build_server_with_handle(
        &self,
        ctx: GfxContext,
    ) -> Option<(ironrdp_server::GfxDvcBridge, ironrdp_server::GfxServerHandle)> {
        let mut server = ironrdp_egfx::server::GraphicsPipelineServer::new(self.build_gfx_handler(ctx));
        server.set_max_frames_in_flight(30);
        let handle = Arc::new(StdMutex::new(server));
        self.handles.lock().unwrap().push(Arc::clone(&handle));
        Some((ironrdp_server::GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

/// Display that forwards each Display Control layout it receives, without applying it.
struct LayoutDisplay {
    display: TestDisplay,
    monitor_count: u32,
    layouts: UnboundedSender<DisplayControlMonitorLayout>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for LayoutDisplay {
    async fn size(&mut self) -> DesktopSize {
        self.display.size().await
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.display.updates(ctx).await
    }

    async fn monitor_count(&mut self) -> u32 {
        self.monitor_count
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        self.layouts.send(layout).unwrap();
    }
}

// oracle: spec MS-RDPBCGR §2.2.12.1 and §2.2.1.3.10 (the session's layout and corresponding monitor attributes).
// oracle: spec MS-RDPEDISP §3.1.5.2 (the server forwards each valid live monitor layout to the display handler).
#[tokio::test]
async fn monitor_layout_survives_activation_and_live_display_changes() {
    use ironrdp::displaycontrol::client::DisplayControlClient;
    use ironrdp::displaycontrol::pdu::{DeviceScaleFactor, MonitorLayoutEntry, MonitorOrientation};

    let (layouts, mut requests) = mpsc::unbounded_channel();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let seen = Arc::new(StdMutex::new(None));
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(test_tls_identity().make_acceptor().unwrap())
        .with_no_input()
        .with_display_handler(LayoutDisplay {
            display: TestDisplay {
                rx: Arc::new(Mutex::new(display_rx)),
                offers_display_control: true,
            },
            monitor_count: 2,
            layouts,
        })
        .with_connection_handler(Some(Box::new(ConnectionInfoRecorder(Arc::clone(&seen)))))
        .with_honor_client_monitor_layout(true)
        .build();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        Box::pin(server.run_connection(stream)).await
    };
    let client = async {
        let monitors = vec![
            gcc::Monitor {
                left: -512,
                top: 0,
                right: -1,
                bottom: 767,
                flags: gcc::MonitorFlags::empty(),
            },
            gcc::Monitor {
                left: 0,
                top: 0,
                right: 511,
                bottom: 767,
                flags: gcc::MonitorFlags::PRIMARY,
            },
        ];
        let attributes = [150, 200].map(|desktop_scale_factor| gcc::ExtendedMonitorInfo {
            physical_width: 240,
            physical_height: 360,
            orientation: gcc::MonitorOrientation::Portrait,
            desktop_scale_factor,
            device_scale_factor: 140,
        });
        let mut config = default_client_config();
        config.monitor_layout = Some(gcc::ClientMonitorData {
            monitors: monitors.clone(),
        });
        config.monitor_extended_layout = Some(gcc::ClientMonitorExtendedData {
            extended_monitors_info: attributes.to_vec(),
        });
        let (mut framed, result) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(config, client_addr).with_static_channel(
                DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new()))),
            )
        })
        .await;
        assert_eq!(result.monitor_layout.unwrap().monitors, monitors);
        let mut stage = ActiveStageBuilder {
            static_channels: result.static_channels,
            user_channel_id: result.user_channel_id,
            io_channel_id: result.io_channel_id,
            message_channel_id: result.message_channel_id,
            share_id: result.share_id,
            compression_type: result.compression_type,
            enable_server_pointer: result.enable_server_pointer,
            pointer_software_rendering: result.pointer_software_rendering,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);
        let scaled = |entry: MonitorLayoutEntry, scale| {
            entry
                .with_orientation(MonitorOrientation::Portrait)
                .with_physical_dimensions(240, 360)
                .unwrap()
                .with_device_scale_factor(DeviceScaleFactor::Scale140Percent)
                .with_desktop_scale_factor(scale)
                .unwrap()
        };
        let secondary = MonitorLayoutEntry::new_secondary(512, 768)
            .unwrap()
            .with_position(-512, 0)
            .unwrap();
        let primary = scaled(MonitorLayoutEntry::new_primary(512, 768).unwrap(), 200);
        let rescaled = DisplayControlMonitorLayout::new(&[scaled(secondary, 175), primary.clone()]).unwrap();
        let removed = DisplayControlMonitorLayout::new(&[primary]).unwrap();
        for layout in [rescaled, removed] {
            let frame = loop {
                if let Some(frame) = stage.encode_monitor_layout(&layout) {
                    break frame.unwrap();
                }
                serve_one_pdu(&mut stage, &mut framed, &mut image).await;
            };
            framed.write_all(&frame).await.unwrap();
            assert_eq!(requests.recv().await.unwrap(), layout);
        }
        let info = seen.lock().unwrap().take().unwrap();
        assert_eq!(info.client_monitors, monitors);
        assert_eq!(info.client_monitors_ex, attributes);
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = serve => panic!("server ended before the display updates: {result:?}"),
            () = client => {}
        }
    })
    .await
    .expect("monitor changes reached the display");
}

/// An `ironrdp-client` session with RDPGFX and Display Control against a server whose
/// graphics pipeline the test drives.
struct GfxResizeSession {
    pipelines: Arc<StdMutex<Vec<ironrdp_server::GfxServerHandle>>>,
    events: UnboundedSender<ServerEvent>,
    layouts: UnboundedReceiver<DisplayControlMonitorLayout>,
    input: ironrdp_client::rdp::RdpInputSender,
    output: ironrdp_client::output_channel::OutputEventReceiver,
}

impl GfxResizeSession {
    async fn wait_for_graphics(&self) {
        while !self
            .pipelines
            .lock()
            .unwrap()
            .first()
            .is_some_and(|p| p.lock().unwrap().is_ready())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn resize(&self, width: u16, height: u16) {
        self.input
            .try_send(ironrdp_client::rdp::RdpInputEvent::Resize {
                width,
                height,
                scale_factor: 100,
                physical_size: None,
            })
            .unwrap();
    }

    async fn confirm_resize(&mut self, width: u16, height: u16) {
        self.resize(width, height);
        assert_eq!(
            self.next_layout().await.desktop_size(),
            (u32::from(width), u32::from(height))
        );
        self.reset((width, height)).await;
    }

    fn assert_connected(event: &ironrdp_client::rdp::RdpOutputEvent) {
        use ironrdp_client::rdp::RdpOutputEvent;

        assert!(
            !matches!(
                event,
                RdpOutputEvent::DisplayResizeFallback(_) | RdpOutputEvent::Terminated(_)
            ),
            "unexpected session event: {event:?}"
        );
    }

    async fn next_layout(&mut self) -> DisplayControlMonitorLayout {
        loop {
            tokio::select! {
                layout = self.layouts.recv() => return layout.unwrap(),
                output = self.output.recv() => Self::assert_connected(&output.expect("client remains connected")),
            }
        }
    }

    async fn reset(&mut self, expected: (u16, u16)) {
        use ironrdp_client::rdp::RdpOutputEvent;

        let messages = {
            let handle = Arc::clone(&self.pipelines.lock().unwrap()[0]);
            let mut gfx = handle.lock().unwrap();
            gfx.resize(expected.0, expected.1);
            ironrdp_dvc::encode_dvc_messages(
                gfx.channel_id().unwrap(),
                gfx.drain_output(),
                ironrdp_svc::ChannelFlags::empty(),
            )
            .unwrap()
        };
        self.events
            .send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                messages,
            }))
            .unwrap();
        loop {
            match self.output.recv().await.expect("client remains connected") {
                RdpOutputEvent::DesktopSize(size) if (size.width, size.height) == expected => break,
                event => Self::assert_connected(&event),
            }
        }
    }

    async fn expect_fallback(&mut self) {
        use ironrdp_client::rdp::{DisplayResizeFallbackReason, RdpOutputEvent};

        loop {
            let event = self.output.recv().await.expect("client reports the fallback");
            if let RdpOutputEvent::DisplayResizeFallback(reason) = event {
                assert_eq!(reason, DisplayResizeFallbackReason::ReactivationTimedOut);
                break;
            }
            Self::assert_connected(&event);
            if let RdpOutputEvent::DesktopSize(size) = event {
                assert_ne!((size.width, size.height), (1200, 800), "unexpected resize completion");
            }
        }
    }
}

async fn with_gfx_resize_session<F, Fut>(monitor_count: u32, body: F)
where
    F: FnOnce(GfxResizeSession) -> Fut,
    Fut: Future<Output = ()>,
{
    use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination};
    use ironrdp_client::rdp::RdpClient;

    let (layout_tx, layout_rx) = mpsc::unbounded_channel();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let pipelines = Arc::new(StdMutex::new(Vec::new()));
    let identity = test_tls_identity();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(identity.make_acceptor().unwrap())
        .with_input_handler(TestInputHandler)
        .with_display_handler(LayoutDisplay {
            display: TestDisplay {
                rx: Arc::new(Mutex::new(display_rx)),
                offers_display_control: true,
            },
            monitor_count,
            layouts: layout_tx,
        })
        .with_gfx_factory(Some(Box::new(WindowGfxFactory {
            handles: Arc::clone(&pipelines),
        })))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let handle = server.handle().clone();
    let events = server.event_sender().clone();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move { server.run().await });
            let address = handle.local_addr().await.unwrap().unwrap();
            let config = ConfigBuilder::new()
                .with_destination(Destination::from_parts("127.0.0.1", address.port()))
                .with_username(USERNAME)
                .with_password(PASSWORD)
                .with_credssp(false)
                .with_client_build(1)
                .with_client_dir("C:\\")
                .with_client_name("resize-test")
                .with_platform(MajorPlatformType::WINDOWS)
                .with_clipboard(ClipboardType::Disable)
                .with_graphics_pipeline(true)
                .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
                .build()
                .unwrap();
            let (output_tx, output_rx) = ironrdp_client::output_channel::output_channel(64);
            let client = RdpClient::new(config, output_tx);
            let input = client.input_sender();
            let client_task = tokio::task::spawn_local(client.run());
            let result = tokio::time::timeout(
                Duration::from_secs(15),
                body(GfxResizeSession {
                    pipelines,
                    events,
                    layouts: layout_rx,
                    input: input.clone(),
                    output: output_rx,
                }),
            )
            .await;
            input.request_close();
            let _ = tokio::time::timeout(Duration::from_secs(5), client_task).await;
            server_task.abort();
            result.expect("the resize scenario finishes in time");
        })
        .await;
}

// oracle: spec MS-RDPEDISP §1.3: RDPGFX sessions restart surfaces instead of deactivating/reactivating.
#[tokio::test]
async fn graphics_reset_completes_resize_and_releases_the_next_layout_without_reconnecting() {
    use ironrdp_client::rdp::RdpOutputEvent;

    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.resize(1200, 800);
        assert_eq!(session.layouts.recv().await.unwrap().desktop_size(), (1200, 800));
        session.resize(1600, 900);
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The final reset is server-initiated, with no request outstanding.
        for expected in [(1200, 800), (1600, 900), (1280, 720)] {
            session.reset(expected).await;
            if expected == (1200, 800) {
                assert_eq!(session.next_layout().await.desktop_size(), (1600, 900));
            }
        }
        assert!(matches!(
            session.layouts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        // Stay beyond the old fallback deadline, without sending even one frame.
        let settle = tokio::time::sleep(Duration::from_secs(4));
        tokio::pin!(settle);
        loop {
            tokio::select! {
                () = &mut settle => break,
                output = session.output.recv() => match output.expect("client remains connected") {
                    RdpOutputEvent::DisplayResizeFallback(reason) => panic!("unexpected reconnect: {reason:?}"),
                    RdpOutputEvent::Connected => panic!("unexpected second connection"),
                    RdpOutputEvent::Terminated(result) => panic!("unexpected termination: {result:?}"),
                    _ => {}
                }
            }
        }
        assert_eq!(session.pipelines.lock().unwrap().len(), 1);
    })
    .await;
}

// oracle: mutant a repeated confirmed layout is sent again, leaving the following resize queued.
#[tokio::test]
async fn a_confirmed_resize_does_not_require_a_second_reset() {
    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.confirm_resize(1200, 800).await;
        // An unsolicited reset at the current size keeps the last confirmed layout.
        session.reset((1200, 800)).await;
        session.resize(1200, 800);
        session.resize(1440, 900);
        assert_eq!(session.next_layout().await.desktop_size(), (1440, 900));
    })
    .await;
}

// oracle: mutant holding up the queue until the server reports exactly the requested size.
#[tokio::test]
async fn a_server_adjusted_size_releases_the_next_layout() {
    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.resize(1200, 800);
        assert_eq!(session.next_layout().await.desktop_size(), (1200, 800));
        session.resize(1440, 900);
        session.reset((1280, 800)).await;
        assert_eq!(session.next_layout().await.desktop_size(), (1440, 900));
    })
    .await;
}

// oracle: mutant an ignored scale change forces the next pixel resize to reconnect.
#[tokio::test]
async fn an_ignored_scale_change_does_not_block_a_resize() {
    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.confirm_resize(1200, 800).await;
        session
            .input
            .try_send(ironrdp_client::rdp::RdpInputEvent::Resize {
                width: 1200,
                height: 800,
                scale_factor: 150,
                physical_size: None,
            })
            .unwrap();
        let scaled = session.next_layout().await;
        assert_eq!(scaled.monitors()[0].desktop_scale_factor(), Some(150));
        // The server sends no reset for the scale change.
        session.resize(1440, 900);
        assert_eq!(session.next_layout().await.desktop_size(), (1440, 900));
        session.reset((1440, 900)).await;
        assert_eq!(session.pipelines.lock().unwrap().len(), 1);
    })
    .await;
}

// oracle: mutant reconnecting or treating a physical size as confirmed after a silent server.
#[tokio::test]
async fn an_ignored_physical_size_can_be_retried_after_the_deadline() {
    use ironrdp_client::rdp::RdpInputEvent;

    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.confirm_resize(1200, 800).await;
        let request = |width_mm| RdpInputEvent::Resize {
            width: 1200,
            height: 800,
            scale_factor: 100,
            physical_size: Some((width_mm, 200)),
        };
        session.input.try_send(request(300)).unwrap();
        assert_eq!(
            session.next_layout().await.monitors()[0].physical_dimensions(),
            Some((300, 200))
        );

        // Retry just after the deadline, when the timer and input may both be ready.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::time::resume();
        for width_mm in [300, 320] {
            session.input.try_send(request(width_mm)).unwrap();
            assert_eq!(
                session.next_layout().await.monitors()[0].physical_dimensions(),
                Some((width_mm, 200))
            );
            session.reset((1200, 800)).await;
        }
    })
    .await;
}

// oracle: mutant comparing the original monitor layout before fitting it to the server limit.
#[tokio::test]
async fn a_repeated_layout_fitted_to_one_monitor_is_sent_only_once() {
    use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;
    use ironrdp_client::rdp::RdpInputEvent;

    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        let layout = DisplayControlMonitorLayout::new(&[
            MonitorLayoutEntry::new_primary(1200, 800).unwrap(),
            MonitorLayoutEntry::new_secondary(800, 800)
                .unwrap()
                .with_position(1200, 0)
                .unwrap(),
        ])
        .unwrap();
        session
            .input
            .try_send(RdpInputEvent::MonitorLayout(layout.clone()))
            .unwrap();
        assert_eq!(session.next_layout().await.desktop_size(), (1200, 800));
        session.reset((1200, 800)).await;
        session.input.try_send(RdpInputEvent::MonitorLayout(layout)).unwrap();
        session.resize(1440, 900);
        assert_eq!(session.next_layout().await.desktop_size(), (1440, 900));
    })
    .await;
}

// oracle: mutant completing a resize as soon as the server receives the layout.
#[tokio::test]
async fn graphics_resize_without_a_reset_falls_back_to_reconnecting() {
    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.resize(1200, 800);
        assert_eq!(session.next_layout().await.desktop_size(), (1200, 800));
        session.expect_fallback().await;
    })
    .await;
}

// oracle: mutant cancelling the fallback on a reset at the original size.
#[tokio::test]
async fn an_unrelated_reset_keeps_the_resize_fallback() {
    with_gfx_resize_session(1, |mut session| async move {
        session.wait_for_graphics().await;
        session.resize(1200, 800);
        assert_eq!(session.next_layout().await.desktop_size(), (1200, 800));
        session.reset((DESKTOP_WIDTH, DESKTOP_HEIGHT)).await;
        session.expect_fallback().await;
    })
    .await;
}

// oracle: mutant treating a change in topology within the same bounds as metadata.
#[tokio::test]
async fn two_monitors_replacing_one_keep_the_resize_fallback() {
    use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;
    use ironrdp_client::rdp::RdpInputEvent;

    with_gfx_resize_session(2, |mut session| async move {
        session.wait_for_graphics().await;
        session.confirm_resize(1200, 800).await;
        let layout = DisplayControlMonitorLayout::new(&[
            MonitorLayoutEntry::new_primary(600, 800).unwrap(),
            MonitorLayoutEntry::new_secondary(600, 800)
                .unwrap()
                .with_position(600, 0)
                .unwrap(),
        ])
        .unwrap();
        session
            .input
            .try_send(RdpInputEvent::MonitorLayout(layout.clone()))
            .unwrap();
        assert_eq!(session.next_layout().await, layout);
        session.expect_fallback().await;
    })
    .await;
}

/// Server EGFX handler that reports the client's advertised capabilities.
struct TestGfxFactory {
    caps_tx: UnboundedSender<()>,
}

impl ServerEventSender for TestGfxFactory {
    fn set_sender(&mut self, _sender: UnboundedSender<ServerEvent>) {}
}

impl GfxServerFactory for TestGfxFactory {
    fn build_gfx_handler(&self, _: GfxContext) -> Box<dyn ironrdp_egfx::server::GraphicsPipelineHandler> {
        Box::new(TestGfxHandler {
            caps_tx: self.caps_tx.clone(),
        })
    }
}

struct TestGfxHandler {
    caps_tx: UnboundedSender<()>,
}

impl ironrdp_egfx::server::GraphicsPipelineHandler for TestGfxHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {
        let _ = self.caps_tx.send(());
    }

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {}
}

/// Client end of the EGFX channel that records what the server sends on it.
#[derive(Default)]
struct TestEgfxClient {
    channel_id: Arc<StdMutex<Option<u32>>>,
    received: Arc<StdMutex<Vec<Vec<u8>>>>,
}

impl_as_any!(TestEgfxClient);

impl DvcProcessor for TestEgfxClient {
    fn channel_name(&self) -> &str {
        "Microsoft::Windows::RDS::Graphics"
    }

    fn start(&mut self, channel_id: u32) -> pdu::PduResult<Vec<DvcMessage>> {
        *self.channel_id.lock().unwrap() = Some(channel_id);
        Ok(vec![Box::new(v8_capabilities())])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> pdu::PduResult<Vec<DvcMessage>> {
        self.received.lock().unwrap().push(payload.to_vec());
        Ok(Vec::new())
    }
}

impl DvcClientProcessor for TestEgfxClient {}

fn v8_capabilities() -> GfxPdu {
    GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    }]))
}

struct RawDvcPayload(Vec<u8>);

impl ironrdp::core::Encode for RawDvcPayload {
    fn encode(&self, dst: &mut ironrdp::core::WriteCursor<'_>) -> ironrdp::core::EncodeResult<()> {
        ironrdp::core::ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RawDvcPayload"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawDvcPayload {}

/// By default a connection is sent an auto-reconnect cookie as soon as it is
/// active.
#[tokio::test]
async fn an_auto_reconnect_cookie_is_sent_at_activation_by_default() {
    let (at_activation, _) = auto_reconnect_session(false).await;
    assert!(at_activation, "the cookie goes to every connection at activation");
}

/// On request, a connection gets no cookie at activation, only once the
/// embedder issues one, for instance after its own logon screen.
#[tokio::test]
async fn an_auto_reconnect_cookie_on_request_waits_for_the_embedder() {
    let (at_activation, after_request) = auto_reconnect_session(true).await;
    assert!(!at_activation, "no cookie before the embedder asks for one");
    assert!(after_request, "the cookie the embedder issued reaches the client");
}

/// The hourly cookie update keeps reaching a connection that was issued a cookie, also
/// after a Deactivation-Reactivation pass on that connection. Time is paused once the
/// connection is up, so the hour passes at once without tripping the server's own handshake
/// timeout.
#[tokio::test]
async fn the_hourly_auto_reconnect_update_survives_a_reactivation() {
    let update_after_reactivation = with_auto_reconnect_server(true, async |server_addr, cookie_handle, display_tx| {
        let mut probe = CookieProbe::connect(server_addr, None).await;
        cookie_handle
            .set(Some(ServerAutoReconnect {
                logon_id: 1,
                random_bits: [0x33; 16],
            }))
            .expect("issue the cookie");
        assert!(
            probe.cookie_within(Duration::from_secs(5)).await,
            "the issued cookie arrives"
        );

        probe.reactivate(&display_tx).await;

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
        let update = probe.cookie_within(Duration::from_secs(30)).await;
        probe.disconnect().await;
        update
    })
    .await;

    assert!(
        update_after_reactivation,
        "the hourly update still goes to the connection that holds a cookie"
    );
}

/// The hourly cookie update goes only to a connection that was issued a cookie: a
/// connection the embedder never vouched for gets none, even when an earlier connection
/// was issued one, and also after its own Deactivation-Reactivation pass.
#[tokio::test]
async fn the_hourly_auto_reconnect_update_skips_a_connection_that_was_never_issued_a_cookie() {
    let update = with_auto_reconnect_server(true, async |server_addr, cookie_handle, display_tx| {
        let mut issued = CookieProbe::connect(server_addr, None).await;
        cookie_handle
            .set(Some(ServerAutoReconnect {
                logon_id: 1,
                random_bits: [0x44; 16],
            }))
            .expect("issue the cookie");
        assert!(
            issued.cookie_within(Duration::from_secs(5)).await,
            "the issued cookie arrives"
        );
        issued.disconnect().await;

        let mut unvouched = CookieProbe::connect(server_addr, None).await;
        unvouched.reactivate(&display_tx).await;

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
        let update = unvouched.cookie_within(Duration::from_secs(30)).await;
        unvouched.disconnect().await;
        update
    })
    .await;

    assert!(!update, "no cookie goes to a connection the embedder never vouched for");
}

const LOGON_USER: &str = "alice";
const LOGON_PASSWORD: &str = "secret";
const LOGON_DOMAIN: &str = "CORP";
const LOGON_ID: u32 = 0x0102_0304;
/// The random bits of the cookie the tests have the server send once they have seen what came before it.
const MARKER: [u8; 16] = [0xc3; 16];

/// Rewrites a frame the client writes, returning `None` for a frame it leaves alone.
type FrameRewrite = fn(&[u8]) -> Option<Vec<u8>>;

/// The server tells every client that the user logged on, in the form the client asked for: logon information
/// for a client that set INFO_LOGONNOTIFY, in the long form when it also set LONG_CREDENTIALS_SUPPORTED, and a
/// plain notification otherwise.
// oracle: spec MS-RDPBCGR §3.3.5.10.1
// The IronRDP client sets INFO_LOGONNOTIFY and LONG_CREDENTIALS_SUPPORTED, so the other cases rewrite what it sends.
#[rstest::rstest]
#[case::logon_notify(
    Some::<FrameRewrite>(confirm_active_without_long_credentials),
    InfoType::Logon,
    Some((LOGON_USER, LOGON_DOMAIN))
)]
#[case::logon_notify_with_long_credentials(None, InfoType::LogonLong, Some((LOGON_USER, LOGON_DOMAIN)))]
#[case::no_logon_notify(Some::<FrameRewrite>(client_info_without_logon_notify), InfoType::PlainNotify, None)]
#[tokio::test]
async fn the_logon_notification_follows_the_client_flags(
    #[case] rewrite: Option<FrameRewrite>,
    #[case] info_type: InfoType,
    #[case] logon: Option<(&str, &str)>,
) {
    let session = logon_session(rewrite, LOGON_USER, LOGON_DOMAIN).await;

    let expected = (
        info_type,
        logon.map(|(user, domain)| (user.to_owned(), domain.to_owned())),
    );
    assert_eq!(session.logon_notifications(), [expected]);
}

/// Logon information goes out only when the user and domain fit its fixed fields, which hold 25 and 255 UTF-16
/// code units before the null terminator; otherwise the client gets a plain notification.
// oracle: spec MS-RDPBCGR §2.2.10.1.1.1 (which names fit: Domain is 26 and UserName 256 Unicode characters, each
// null-terminated)
// oracle: mutant failing the connection or truncating a name that does not fit, instead of a plain notification
#[rstest::rstest]
#[case::domain_of_25_units(LOGON_USER.to_owned(), "D".repeat(25), InfoType::Logon)]
#[case::domain_of_26_units(LOGON_USER.to_owned(), "D".repeat(26), InfoType::PlainNotify)]
#[case::domain_of_25_units_ending_in_a_surrogate_pair(
    LOGON_USER.to_owned(),
    format!("{}\u{1f600}", "D".repeat(23)),
    InfoType::Logon
)]
#[case::domain_of_26_units_ending_in_a_surrogate_pair(
    LOGON_USER.to_owned(),
    format!("{}\u{1f600}", "D".repeat(24)),
    InfoType::PlainNotify
)]
#[case::user_name_of_255_units("u".repeat(255), LOGON_DOMAIN.to_owned(), InfoType::Logon)]
#[case::user_name_of_256_units("u".repeat(256), LOGON_DOMAIN.to_owned(), InfoType::PlainNotify)]
#[tokio::test]
async fn logon_information_is_sent_only_when_the_names_fit(
    #[case] user: String,
    #[case] domain: String,
    #[case] info_type: InfoType,
) {
    // The fixed fields are those of the short form, which a client without LONG_CREDENTIALS_SUPPORTED gets.
    let session = logon_session(
        Some::<FrameRewrite>(confirm_active_without_long_credentials),
        &user,
        &domain,
    )
    .await;

    let info_types = session
        .logon_notifications()
        .into_iter()
        .map(|(info_type, _)| info_type)
        .collect::<Vec<_>>();
    assert_eq!(info_types, [info_type]);
}

/// The plain notification is laid out as the specification defines it, independently of how IronRDP decodes it.
// oracle: spec MS-RDPBCGR §2.2.10.1 §2.2.8.1.1.1.1 §2.2.8.1.1.1.2 §2.2.10.1.1 §2.2.10.1.1.3, laid out as in the
// §4.3.2 example
#[tokio::test]
async fn the_plain_logon_notification_is_encoded_as_specified() {
    let session = logon_session(
        Some::<FrameRewrite>(client_info_without_logon_notify),
        LOGON_USER,
        LOGON_DOMAIN,
    )
    .await;
    let frame = session
        .infos
        .iter()
        .find(|(_, info)| info.info_type == InfoType::PlainNotify)
        .map(|(frame, _)| frame.clone())
        .expect("a plain notification");

    let [user_hi, user_lo] = (session.user_channel_id - 1001).to_be_bytes();
    let [io_hi, io_lo] = session.io_channel_id.to_be_bytes();
    let [source_lo, source_hi] = session.user_channel_id.to_le_bytes();
    let mut expected = vec![
        0x03, 0x00, 0x02, 0x65, // TPKT header, length = 613
        0x02, 0xf0, 0x80, // X.224 Data TPDU
        0x68, user_hi, user_lo, io_hi, io_lo, // SendDataIndication, initiator (user channel), channelId (I/O)
        0x70,  // dataPriority = high, segmentation = begin | end
        0x82, 0x56, // userData length = 598
        0x56, 0x02, // totalLength = 598
        0x17, 0x00, // pduType = TS_PROTOCOL_VERSION | PDUTYPE_DATAPDU
        source_lo, source_hi, // pduSource
        0x00, 0x00, 0x00, 0x00, // shareID
        0x00, // pad1
        0x02, // streamID = STREAM_MED
        0x00, 0x00, // uncompressedLength, masked below
        0x26, // pduType2 = PDUTYPE2_SAVE_SESSION_INFO
        0x00, // compressedType
        0x00, 0x00, // compressedLength
        0x02, 0x00, 0x00, 0x00, // infoType = INFOTYPE_LOGON_PLAINNOTIFY
    ];
    expected.resize(expected.len() + 576, 0x00); // Pad

    // The specification's examples disagree on what uncompressedLength counts, so it is not compared.
    const UNCOMPRESSED_LENGTH: core::ops::Range<usize> = 27..29;
    let mut actual = frame;
    if let Some(field) = actual.get_mut(UNCOMPRESSED_LENGTH) {
        field.fill(0);
    }
    assert_eq!(actual, expected);
}

/// The session the logon information names is the one the auto-reconnect cookie names.
// oracle: spec MS-RDPBCGR §2.2.4.2 §2.2.10.1.1.1 (LogonId and SessionId both identify the session)
#[tokio::test]
async fn the_logon_information_names_the_auto_reconnect_session() {
    let session = logon_session(None, LOGON_USER, LOGON_DOMAIN).await;

    let session_ids = session
        .infos
        .iter()
        .filter_map(|(_, info)| match &info.info_data {
            InfoData::LogonInfoV1(LogonInfoVersion1 { logon_info })
            | InfoData::LogonInfoV2(LogonInfoVersion2 { logon_info }) => Some(logon_info.session_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(session_ids, [LOGON_ID]);
}

/// The logon notification goes out once per connection, and not again when a Deactivation-Reactivation Sequence
/// activates the same connection again.
#[tokio::test]
async fn the_logon_notification_is_sent_once_per_connection() {
    let (at_activation, after_reactivation) =
        with_logon_server(false, async |server_addr, cookie_handle, _server_handle, display_tx| {
            let mut probe = CookieProbe::connect(server_addr, None).await;
            let at_activation = probe.logon_notifications_until_marker(&cookie_handle).await;
            probe.reactivate(&display_tx).await;
            let after_reactivation = probe.logon_notifications_until_marker(&cookie_handle).await;
            probe.disconnect().await;
            (at_activation, after_reactivation)
        })
        .await;

    // oracle: spec MS-RDPBCGR §3.3.5.10.1
    assert_eq!(at_activation, 1, "one logon notification at activation");
    // oracle: mutant sending the logon notification again at each activation
    assert_eq!(after_reactivation, 0, "none after a reactivation");
}

/// On request, the client hears of the logon only once the embedder says the user has logged on.
// oracle: mutant notifying at activation regardless of the request mode, or never on the embedder's signal
#[tokio::test]
async fn a_logon_notification_on_request_waits_for_the_embedder() {
    let (before, after) = with_logon_server(true, async |server_addr, cookie_handle, server_handle, _display_tx| {
        let mut probe = CookieProbe::connect(server_addr, None).await;
        let before = probe.logon_notifications_until_marker(&cookie_handle).await;
        server_handle.logon_completed().expect("signal the logon");
        let after = probe.logon_notifications_until_marker(&cookie_handle).await;
        probe.disconnect().await;
        (before, after)
    })
    .await;

    assert_eq!(before, 0, "none before the embedder signals the logon");
    assert_eq!(after, 1, "one once it does");
}

/// A connection is told of its logon at most once, however often the embedder signals it.
// oracle: mutant sending a logon notification for each signal
#[rstest::rstest]
#[case::at_activation(false)]
#[case::on_request(true)]
#[tokio::test]
async fn a_connection_gets_at_most_one_logon_notification(#[case] on_request: bool) {
    let notifications = with_logon_server(
        on_request,
        async |server_addr, cookie_handle, server_handle, _display_tx| {
            let mut probe = CookieProbe::connect(server_addr, None).await;
            server_handle.logon_completed().expect("signal the logon");
            server_handle.logon_completed().expect("signal the logon again");
            let notifications = probe.logon_notifications_until_marker(&cookie_handle).await;
            probe.disconnect().await;
            notifications
        },
    )
    .await;

    assert_eq!(notifications, 1);
}

/// A logon signal belongs to the connection that was current when the embedder sent it. One the server never read
/// before that connection was replaced must not reach the replacement, whose user has not logged on. The server is
/// driven the way an embedder drives it, with the signal queued before the next connection is served.
// oracle: mutant keeping a logon signal across the connection it was sent for
#[tokio::test]
async fn a_logon_signal_for_a_replaced_connection_does_not_reach_its_replacement() {
    let (mut server, _display_tx) = logon_server(true);
    let cookie_handle = server.auto_reconnect_cookie_handle();
    server.handle().logon_completed().expect("queue the stale signal");

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind listener");
    let server_addr = listener.local_addr().expect("listener address");
    let server_handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    let (stale, fresh) = local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                let (stream, _) = listener.accept().await.expect("accept connection");
                Box::pin(server.run_connection(stream)).await.unwrap();
            });

            let client = tokio::task::spawn_local(async move {
                let mut probe = CookieProbe::connect(server_addr, None).await;
                let stale = probe.logon_notifications_until_marker(&cookie_handle).await;
                server_handle.logon_completed().expect("signal the logon");
                let fresh = probe.logon_notifications_until_marker(&cookie_handle).await;
                probe.disconnect().await;
                (stale, fresh)
            });

            // The server task waits for the client's connection, so a client that fails before it connects must end
            // the test instead of leaving it waiting on the server.
            let ((), client) = tokio::try_join!(server, client).expect("server and client tasks");
            client
        })
        .await;

    assert_eq!(
        stale, 0,
        "a signal queued for a connection that is gone must not reach its replacement"
    );
    assert_eq!(fresh, 1, "a signal sent for the live connection still reaches it");
}

/// What a client saw of the server's Save Session Info PDUs up to the marker cookie, and the channels they came on.
struct LogonSession {
    /// Each Save Session Info PDU with the frame that carried it, in order.
    infos: Vec<(Vec<u8>, SaveSessionInfoPdu)>,
    user_channel_id: u16,
    io_channel_id: u16,
}

impl LogonSession {
    fn logon_notifications(&self) -> Vec<(InfoType, Option<(String, String)>)> {
        self.infos
            .iter()
            .filter_map(|(_, info)| logon_notification(info))
            .collect()
    }
}

/// Connects a client logging on as `user` in `domain` to a server holding an auto-reconnect cookie for
/// [`LOGON_ID`], with `rewrite` applied to what the client writes, and reports the Save Session Info PDUs the
/// client receives before the marker cookie the server is asked to send once the connection is up.
async fn logon_session(rewrite: Option<FrameRewrite>, user: &str, domain: &str) -> LogonSession {
    let identity = test_tls_identity();
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(identity.make_acceptor().expect("failed to build TLS acceptor"))
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .with_auto_reconnect_cookie(Some(ServerAutoReconnect {
            logon_id: LOGON_ID,
            random_bits: [0x5a; 16],
        }))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: user.to_owned(),
        password: LOGON_PASSWORD.into(),
        domain: Some(domain.to_owned()),
    }));
    let ev = server.event_sender().clone();
    let cookie_handle = server.auto_reconnect_cookie_handle();
    let rewritten = Arc::new(AtomicBool::new(false));
    let (user, domain) = (user.to_owned(), domain.to_owned());

    let local = tokio::task::LocalSet::new();
    let session = Box::pin(local.run_until({
        let rewritten = Arc::clone(&rewritten);
        async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let make_connector = |client_addr| {
                connector::ClientConnector::new(
                    connector::Config {
                        credentials: connector::Credentials::UsernamePassword {
                            username: user,
                            password: LOGON_PASSWORD.into(),
                        },
                        domain: Some(domain),
                        // The default cookie carries the user name, which may not fit the Connection Request.
                        request_data: Some(pdu::nego::NegoRequestData::cookie("logon".to_owned())),
                        ..default_client_config()
                    },
                    client_addr,
                )
            };
            let (mut framed, connection_result) = connect_client_with(server_addr, make_connector, |stream| {
                ClientFrameRewrite::new(stream, rewrite, rewritten)
            })
            .await
            .expect("finalize connection");
            let user_channel_id = connection_result.user_channel_id;
            let io_channel_id = connection_result.io_channel_id;
            let mut stage = ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id,
                io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT);

            let infos = save_session_infos_until_marker(&mut stage, &mut image, &mut framed, &cookie_handle).await;

            drop(display_tx);
            server_task.abort();
            LogonSession {
                infos,
                user_channel_id,
                io_channel_id,
            }
        }
    }))
    .await;

    assert_eq!(
        rewritten.load(Ordering::Relaxed),
        rewrite.is_some(),
        "the client's frame was not rewritten"
    );
    session
}

/// A server like [`auto_reconnect_server`] that sends the cookie at activation, and the logon notification at
/// activation or on request.
fn logon_server(logon_on_request: bool) -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    let (mut server, display_tx) = auto_reconnect_server(false);
    server.set_logon_notification_on_request(logon_on_request);
    (server, display_tx)
}

/// Runs `client` against a [`logon_server`], like [`with_auto_reconnect_server`], also handing it the server
/// handle.
async fn with_logon_server<F, Fut, T>(logon_on_request: bool, client: F) -> T
where
    F: FnOnce(
            SocketAddr,
            server::AutoReconnectCookieHandle,
            server::RdpServerHandle,
            UnboundedSender<DisplayUpdate>,
        ) -> Fut
        + 'static,
    Fut: Future<Output = T>,
    T: 'static,
{
    let (server, display_tx) = logon_server(logon_on_request);
    with_server(server, display_tx, client).await
}

/// The type of a logon notification, with the user and domain it reports, or `None` for another Save Session
/// Info PDU.
fn logon_notification(info: &SaveSessionInfoPdu) -> Option<(InfoType, Option<(String, String)>)> {
    let logon = match &info.info_data {
        InfoData::LogonInfoV1(LogonInfoVersion1 { logon_info })
        | InfoData::LogonInfoV2(LogonInfoVersion2 { logon_info }) => {
            let [user, domain] = [&logon_info.user_name, &logon_info.domain_name].map(|name| {
                name.to_native()
                    .expect("test server sends valid logon names")
                    .into_owned()
            });
            Some((user, domain))
        }
        InfoData::PlainNotify => None,
        InfoData::LogonExtended(_) => return None,
    };
    Some((info.info_type, logon))
}

/// The Save Session Info PDU `frame` carries, if it is one.
fn save_session_info(frame: &[u8]) -> Option<SaveSessionInfoPdu> {
    let indication = decode::<X224<pdu::mcs::SendDataIndication<'_>>>(frame).ok()?.0;
    match decode::<ShareControlHeader>(&indication.user_data)
        .ok()?
        .share_control_pdu
    {
        ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::SaveSessionInfo(info),
            ..
        }) => Some(info),
        _ => None,
    }
}

/// Has the server send a cookie with the [`MARKER`] random bits through `cookie_handle`, and returns the Save
/// Session Info PDUs that arrive before it, with their frames, answering what the client must answer meanwhile.
///
/// The server handles the request in its session loop, so everything it sent at activation, and for every event
/// queued before the request, arrives first.
async fn save_session_infos_until_marker<S>(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    framed: &mut Framed<TokioStream<S>>,
    cookie_handle: &server::AutoReconnectCookieHandle,
) -> Vec<(Vec<u8>, SaveSessionInfoPdu)>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    cookie_handle
        .set(Some(ServerAutoReconnect {
            logon_id: LOGON_ID,
            random_bits: MARKER,
        }))
        .expect("request the marker cookie");

    let mut infos = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (action, frame) = tokio::time::timeout_at(deadline, framed.read_pdu())
            .await
            .expect("the marker cookie arrives")
            .expect("read PDU");
        if let Some(info) = save_session_info(&frame) {
            if matches!(
                &info.info_data,
                InfoData::LogonExtended(extended)
                    if extended.auto_reconnect.as_ref().is_some_and(|cookie| cookie.random_bits == MARKER)
            ) {
                return infos;
            }
            infos.push((frame.to_vec(), info));
        }
        for output in stage.process(image, action, &frame, None).expect("stage process") {
            if let ActiveStageOutput::ResponseFrame(response) = output {
                framed.write_all(&response).await.expect("write response frame");
            }
        }
    }
}

/// Re-encodes `frame` with INFO_LOGONNOTIFY cleared, if it is a Client Info PDU that sets it.
fn client_info_without_logon_notify(frame: &[u8]) -> Option<Vec<u8>> {
    let request = decode::<X224<pdu::mcs::SendDataRequest<'_>>>(frame).ok()?.0;
    let mut info = decode::<pdu::rdp::ClientInfoPdu>(&request.user_data).ok()?;
    if !info.client_info.flags.contains(ClientInfoFlags::LOGON_NOTIFY) {
        return None;
    }
    info.client_info.flags.remove(ClientInfoFlags::LOGON_NOTIFY);
    let user_data = encode_vec(&info).ok()?;
    encode_vec(&X224(pdu::mcs::SendDataRequest {
        user_data: user_data.into(),
        ..request
    }))
    .ok()
}

/// Re-encodes `frame` with LONG_CREDENTIALS_SUPPORTED cleared in its General Capability Set, if it is a Confirm
/// Active PDU.
fn confirm_active_without_long_credentials(frame: &[u8]) -> Option<Vec<u8>> {
    let request = decode::<X224<pdu::mcs::SendDataRequest<'_>>>(frame).ok()?.0;
    let mut header = decode::<ShareControlHeader>(&request.user_data).ok()?;
    let ShareControlPdu::ClientConfirmActive(confirm) = &mut header.share_control_pdu else {
        return None;
    };
    let general = confirm
        .pdu
        .capability_sets
        .iter_mut()
        .find_map(|capability| match capability {
            pdu::rdp::capability_sets::CapabilitySet::General(general) => Some(general),
            _ => None,
        })?;
    general
        .extra_flags
        .remove(GeneralExtraFlags::LONG_CREDENTIALS_SUPPORTED);
    let user_data = encode_vec(&header).ok()?;
    encode_vec(&X224(pdu::mcs::SendDataRequest {
        user_data: user_data.into(),
        ..request
    }))
    .ok()
}

/// Replaces the first slow-path frame the client writes that `rewrite` changes, before TLS encrypts it.
///
/// Until then it reassembles the client's writes into whole TPKT frames, so a frame split across writes, or
/// several frames in one write, are still offered to `rewrite` one frame at a time.
struct ClientFrameRewrite<S> {
    inner: S,
    rewrite: Option<FrameRewrite>,
    rewritten: Arc<AtomicBool>,
    /// The start of a frame not yet written in full by the client.
    partial: Vec<u8>,
    /// Whole frames, rewritten where needed, not yet accepted by `inner`.
    outgoing: Vec<u8>,
}

impl<S> ClientFrameRewrite<S> {
    fn new(inner: S, rewrite: Option<FrameRewrite>, rewritten: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            rewrite,
            rewritten,
            partial: Vec::new(),
            outgoing: Vec::new(),
        }
    }

    fn reassembling(&self) -> bool {
        self.rewrite.is_some() && !self.rewritten.load(Ordering::Relaxed)
    }

    /// Moves every whole frame out of `partial`, through `rewrite` until it changes one.
    fn take_whole_frames(&mut self) {
        loop {
            let len = match self.partial.as_slice() {
                [0x03, _, hi, lo, ..] => usize::from(u16::from_be_bytes([*hi, *lo])),
                [0x03, ..] => return,
                // Not a TPKT frame: nothing more to reassemble.
                _ => self.partial.len(),
            };
            if len == 0 || self.partial.len() < len {
                return;
            }
            let frame = self.partial.drain(..len).collect::<Vec<u8>>();
            let rewritten = self
                .rewrite
                .filter(|_| !self.rewritten.load(Ordering::Relaxed))
                .and_then(|rewrite| rewrite(&frame));
            match rewritten {
                Some(frame) => {
                    self.rewritten.store(true, Ordering::Relaxed);
                    self.outgoing.extend(frame);
                }
                None => self.outgoing.extend(frame),
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> ClientFrameRewrite<S> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while !self.outgoing.is_empty() {
            let written = match Pin::new(&mut self.inner).poll_write(cx, &self.outgoing) {
                Poll::Ready(Ok(written)) => written,
                other => return other.map_ok(|_| ()),
            };
            if written == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            self.outgoing.drain(..written);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ClientFrameRewrite<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ClientFrameRewrite<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if let Poll::Ready(Err(error)) = this.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        if !this.outgoing.is_empty() {
            return Poll::Pending;
        }
        if !this.reassembling() && this.partial.is_empty() {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        this.partial.extend_from_slice(buf);
        this.take_whole_frames();
        if !this.reassembling() {
            this.outgoing.append(&mut this.partial);
        }
        if let Poll::Ready(Err(error)) = this.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

/// Connects a client to `server_addr` and completes the handshake, returning the state
/// needed to drive the connection.
///
/// `cookie`, if given, is presented as an auto-reconnect cookie in the handshake.
async fn connect_active_client(
    server_addr: SocketAddr,
    client_config: connector::Config,
    cookie: Option<ServerAutoReconnect>,
) -> (
    ActiveStage,
    connector::connection_activation::ConnectionActivationFactory,
    Framed<TokioStream<TlsStream<TcpStream>>>,
) {
    let (upgraded_framed, connection_result) = connect_client(server_addr, |client_addr| {
        let connector = connector::ClientConnector::new(client_config, client_addr);
        match cookie {
            Some(cookie) => connector.with_auto_reconnect_cookie(cookie),
            None => connector,
        }
    })
    .await;

    let activation_factory = connection_result.activation_factory;
    let active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();

    (active_stage, activation_factory, upgraded_framed)
}

/// A validator that counts its checks and refuses every one.
struct CountingRefusal(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl server::CredentialValidator for CountingRefusal {
    async fn validate(
        &self,
        _: &server::Credentials,
    ) -> Result<server::CredentialDecision, server::CredentialValidationError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(server::CredentialDecision::Reject)
    }
}

/// `frame` unchanged, if it is a Confirm Active PDU: with [`ClientFrameRewrite`], it records that the client sent one.
fn confirm_active_as_is(frame: &[u8]) -> Option<Vec<u8>> {
    let request = decode::<X224<pdu::mcs::SendDataRequest<'_>>>(frame).ok()?.0;
    let header = decode::<ShareControlHeader>(&request.user_data).ok()?;
    matches!(header.share_control_pdu, ShareControlPdu::ClientConfirmActive(_)).then(|| frame.to_vec())
}

/// A server that never issued a cookie can't match an auto-reconnect packet, so the packet
/// must not defer the Client Info credential check to activation.
// oracle: mutant acceptor taking the packet as an auto-reconnect attempt without a cookie, refused only after the
// client's Confirm Active by the cookie fallback at activation
#[tokio::test]
async fn an_auto_reconnect_packet_to_a_server_without_a_cookie_has_its_credentials_checked() {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let checks = Arc::new(AtomicUsize::new(0));
    let confirmed_active = Arc::new(AtomicBool::new(false));
    let client_confirmed_active = Arc::clone(&confirmed_active);
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(identity.make_acceptor().expect("failed to build TLS acceptor"))
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .with_credential_validator(Some(Arc::new(CountingRefusal(Arc::clone(&checks)))))
        .build();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind listener");
    let server_addr = listener.local_addr().expect("listener address");

    let local = tokio::task::LocalSet::new();
    let connected = local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                let (stream, _) = listener.accept().await.expect("accept connection");
                let _ = Box::pin(server.run_connection(stream)).await;
            });
            let client = tokio::task::spawn_local(async move {
                let mut config = default_client_config();
                config.enable_credssp = false;
                connect_client_with(
                    server_addr,
                    |client_addr| {
                        connector::ClientConnector::new(config, client_addr)
                            .with_auto_reconnect_cookie(stale_auto_reconnect_cookie())
                    },
                    |stream| {
                        ClientFrameRewrite::new(
                            stream,
                            Some::<FrameRewrite>(confirm_active_as_is),
                            client_confirmed_active,
                        )
                    },
                )
                .await
                .is_ok()
            });
            let (server, client) =
                tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(server, client) })
                    .await
                    .expect("the server neither refused nor admitted the client");
            server.expect("server task");
            client.expect("client task")
        })
        .await;

    assert!(!connected, "the refused login does not connect");
    let checks = checks.load(Ordering::SeqCst);
    // oracle: spec MS-RDPBCGR §3.3.5.3.11 (the Client Info credentials are used when logon with the cookie fails)
    assert!(1 <= checks, "the credentials were checked");
    // oracle: mutant the validator running twice on the same credentials
    assert_eq!(checks, 1, "the credentials were checked once");
    assert!(
        !confirmed_active.load(Ordering::SeqCst),
        "the login is refused at Client Info, before the client's Confirm Active"
    );
}

/// A server that holds an auto-reconnect cookie and whose cookies are issued on request or at
/// activation, with the channel that feeds its display.
fn auto_reconnect_server(on_request: bool) -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_auto_reconnect_cookie(Some(issued_auto_reconnect_cookie()))
        .with_auto_reconnect_on_request(on_request)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    (server, display_tx)
}

/// Runs `client` against a server that holds an auto-reconnect cookie and whose cookies are
/// issued on request or at activation. `client` gets the server address, the cookie handle
/// and the channel that feeds the server's display, and the server quits when it returns.
async fn with_auto_reconnect_server<F, Fut, T>(on_request: bool, client: F) -> T
where
    F: FnOnce(SocketAddr, server::AutoReconnectCookieHandle, UnboundedSender<DisplayUpdate>) -> Fut + 'static,
    Fut: Future<Output = T>,
    T: 'static,
{
    let (server, display_tx) = auto_reconnect_server(on_request);
    with_server(
        server,
        display_tx,
        |server_addr, cookie_handle, _server_handle, display_tx| client(server_addr, cookie_handle, display_tx),
    )
    .await
}

/// Runs `server` and `client` until `client` returns, then has the server quit. `client` gets the server address,
/// the cookie handle, the server handle and the channel that feeds the server's display.
async fn with_server<F, Fut, T>(mut server: RdpServer, display_tx: UnboundedSender<DisplayUpdate>, client: F) -> T
where
    F: FnOnce(
            SocketAddr,
            server::AutoReconnectCookieHandle,
            server::RdpServerHandle,
            UnboundedSender<DisplayUpdate>,
        ) -> Fut
        + 'static,
    Fut: Future<Output = T>,
    T: 'static,
{
    let ev = server.event_sender().clone();
    let cookie_handle = server.auto_reconnect_cookie_handle();
    let server_handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let mut server = tokio::task::spawn_local(async move {
                server.run().await.unwrap();
            });

            let client = tokio::task::spawn_local({
                let ev = ev.clone();
                async move {
                    let (tx, rx) = oneshot::channel();
                    ev.send(ServerEvent::GetLocalAddr(tx)).unwrap();
                    let server_addr = rx.await.unwrap().unwrap();
                    client(server_addr, cookie_handle, server_handle, display_tx).await
                }
            });

            // Stop the server once the client is done, also when it panicked, so a failing assertion fails the test
            // instead of leaving it waiting on the server.
            let client = client.await;

            // A `Quit` that a live session reads ends that session only, and the server goes back to listening.
            // That happens when the client returns without disconnecting, so `Quit` is sent again until the server
            // task ends.
            // The first tick completes at once.
            let mut resend = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    result = &mut server => {
                        result.expect("server task");
                        break;
                    }
                    _ = resend.tick() => {
                        let _ = ev.send(ServerEvent::Quit("bye".into()));
                    }
                }
            }

            client.expect("client task")
        })
        .await
}

/// A connected client that reports whether the server sends it an auto-reconnect cookie.
struct CookieProbe {
    stage: ActiveStage,
    activation_factory: connector::connection_activation::ConnectionActivationFactory,
    framed: Framed<TokioStream<TlsStream<TcpStream>>>,
    image: DecodedImage,
}

impl CookieProbe {
    /// Connects to `server_addr`, presenting `cookie` as an auto-reconnect cookie if given.
    async fn connect(server_addr: SocketAddr, cookie: Option<ServerAutoReconnect>) -> Self {
        Self::connect_with(server_addr, default_client_config(), cookie).await
    }

    /// Connects to `server_addr` as [`Self::connect`] does, with `client_config` instead of the default client
    /// configuration.
    async fn connect_with(
        server_addr: SocketAddr,
        client_config: connector::Config,
        cookie: Option<ServerAutoReconnect>,
    ) -> Self {
        let (stage, activation_factory, framed) = connect_active_client(server_addr, client_config, cookie).await;

        Self {
            stage,
            activation_factory,
            framed,
            image: DecodedImage::new(PixelFormat::RgbA32, DESKTOP_WIDTH, DESKTOP_HEIGHT),
        }
    }

    /// Reads for `window` and reports whether a cookie arrived.
    ///
    /// A cookie that never comes, `Ok(false)`, and a connection that ended, `Err` with the step
    /// that noticed, are told apart, so a test that expects no cookie cannot pass because the
    /// connection died.
    async fn watch_for_cookie(&mut self, window: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + window;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let (action, frame) = match tokio::time::timeout(left, self.framed.read_pdu()).await {
                Err(_elapsed) => break,
                Ok(Ok(pdu)) => pdu,
                Ok(Err(error)) => return Err(format!("read PDU: {error}")),
            };
            let outputs = match self.stage.process(&mut self.image, action, &frame, None) {
                Ok(outputs) => outputs,
                Err(error) => return Err(format!("stage process: {error}")),
            };
            for output in outputs {
                match output {
                    ActiveStageOutput::AutoReconnectCookie(_) => return Ok(true),
                    ActiveStageOutput::ResponseFrame(frame) => {
                        if let Err(error) = self.framed.write_all(&frame).await {
                            return Err(format!("write response frame: {error}"));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(false)
    }

    /// How many logon notifications arrive before a marker cookie the server is asked to send now; see
    /// [`save_session_infos_until_marker`].
    async fn logon_notifications_until_marker(&mut self, cookie_handle: &server::AutoReconnectCookieHandle) -> usize {
        save_session_infos_until_marker(&mut self.stage, &mut self.image, &mut self.framed, cookie_handle)
            .await
            .iter()
            .filter(|(_, info)| logon_notification(info).is_some())
            .count()
    }

    /// Whether a cookie arrives while reading for `window`. A connection that ends first fails
    /// the test.
    async fn cookie_within(&mut self, window: Duration) -> bool {
        self.watch_for_cookie(window)
            .await
            .expect("the connection ended while watching for a cookie")
    }

    /// Has the server run a Deactivation-Reactivation Sequence, by resizing its display.
    async fn reactivate(&mut self, display_tx: &UnboundedSender<DisplayUpdate>) {
        display_tx
            .send(DisplayUpdate::Resize(DesktopSize {
                width: 2048,
                height: 2048,
            }))
            .expect("resize the server display");
        tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, async {
            loop {
                let (action, frame) = self.framed.read_pdu().await.expect("read PDU");
                let outputs = self
                    .stage
                    .process(&mut self.image, action, &frame, None)
                    .expect("stage process");
                if outputs
                    .iter()
                    .any(|output| matches!(output, ActiveStageOutput::DeactivateAll))
                {
                    run_reactivation(&mut self.stage, &self.activation_factory, &mut self.framed).await;
                    return;
                }
            }
        })
        .await
        .expect("the server ran a Deactivation-Reactivation Sequence");
    }

    /// Whether the server accepts the cookie this client presented.
    /// An accepted cookie is answered with a fresh one at activation.
    /// A cookie that doesn't verify is a normal logon, which on request gets no cookie until the embedder vouches for
    /// it.
    async fn cookie_accepted(&mut self, window: Duration) -> bool {
        self.watch_for_cookie(window).await.unwrap_or(false)
    }

    async fn disconnect(mut self) {
        for output in self.stage.graceful_shutdown().expect("shutdown") {
            if let ActiveStageOutput::ResponseFrame(frame) = output {
                self.framed.write_all(&frame).await.expect("write frame");
            }
        }
        // Reads until the server closes the connection. The limit ends the reading and does not fail the test: it
        // keeps a connection whose server end is gone from holding the test, and a test that paused time may see the
        // clock jump to it.
        let drain = async {
            while let Ok(pdu) = self.framed.read_pdu().await {
                debug!(?pdu);
            }
        };
        let _ = tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, drain).await;
    }
}

/// Connects a client to a server holding an auto-reconnect cookie, and
/// reports whether the client received a cookie at activation and whether it
/// received one after the server was handed a new one.
async fn auto_reconnect_session(on_request: bool) -> (bool, bool) {
    with_auto_reconnect_server(on_request, async |server_addr, cookie_handle, _display_tx| {
        let mut probe = CookieProbe::connect(server_addr, None).await;
        let at_activation = probe.cookie_within(Duration::from_secs(1)).await;
        cookie_handle
            .set(Some(ServerAutoReconnect {
                logon_id: 1,
                random_bits: [0xa5; 16],
            }))
            .expect("send the new cookie to the server");
        let after_request = probe.cookie_within(Duration::from_secs(5)).await;
        probe.disconnect().await;
        (at_activation, after_request)
    })
    .await
}

/// A cookie the embedder issues replaces the one before it at once, so a client
/// holding the earlier cookie can no longer reconnect with it (MS-RDPBCGR 5.5), while
/// the newer one still works.
#[tokio::test]
async fn an_auto_reconnect_cookie_the_embedder_issues_invalidates_the_previous_one() {
    let first = ServerAutoReconnect {
        logon_id: 1,
        random_bits: [0x11; 16],
    };
    let second = ServerAutoReconnect {
        logon_id: 1,
        random_bits: [0x22; 16],
    };

    let (first_cookie, second_works) = with_auto_reconnect_server(true, {
        let (first, second) = (first.clone(), second.clone());
        async move |server_addr, cookie_handle, _display_tx| {
            // The embedder vouches for one connection, then for another.
            for cookie in [&first, &second] {
                let mut probe = CookieProbe::connect(server_addr, None).await;
                assert!(
                    !probe.cookie_within(Duration::from_secs(1)).await,
                    "no cookie at activation"
                );
                cookie_handle.set(Some(cookie.clone())).expect("issue the cookie");
                assert!(
                    probe.cookie_within(Duration::from_secs(5)).await,
                    "the issued cookie arrives"
                );
                probe.disconnect().await;
            }

            // A verified cookie is sent another one at activation.
            // One that doesn't verify logs on normally, and on request that connection gets no cookie.
            let mut with_first = CookieProbe::connect(server_addr, Some(first)).await;
            let first_cookie = with_first.watch_for_cookie(Duration::from_secs(1)).await;
            drop(with_first);

            let mut with_second = CookieProbe::connect(server_addr, Some(second)).await;
            let second_works = with_second.cookie_accepted(Duration::from_secs(1)).await;
            with_second.disconnect().await;

            (first_cookie, second_works)
        }
    })
    .await;

    // oracle: spec MS-RDPBCGR §3.3.5.3.11 (a cookie that fails falls back to a normal logon)
    // oracle: mutant the fallback reported to the embedder as auto-reconnected
    assert_eq!(
        first_cookie,
        Ok(false),
        "the earlier client's cookie is no longer accepted, so it logs on normally and gets no cookie"
    );
    assert!(second_works, "the newest cookie is accepted");
}

/// A client that is still sending when the server refuses its reconnect gets the reason.
/// The client presents an auto-reconnect cookie the server doesn't hold, and the credential validator rejects its
/// logon, so the server refuses the reconnect whether it refuses the cookie or falls back to the Client Info
/// credentials.
/// The server reads what the client sends until the client closes the connection, so the client's writes don't fail
/// before it has read the reason.
// oracle: mutant closing the connection as soon as the last PDU is written
// oracle: reference FreeRDP/FreeRDP@1845130fb53e:libfreerdp/core/transport.c
#[tokio::test]
async fn a_client_still_sending_when_its_reconnect_is_refused_gets_the_reason() {
    let (mut server, display_tx) = auto_reconnect_server(false);
    server.set_credential_validator(Some(Arc::new(RejectingValidator)));
    server.set_close_timeout_for_test(UNHURRIED_CLOSE);
    let (sent, reason) = with_server(
        server,
        display_tx,
        async |server_addr, _cookie_handle, _server_handle, _display_tx| {
            let unknown = ServerAutoReconnect {
                logon_id: 1,
                random_bits: [0x66; 16],
            };
            let mut probe = CookieProbe::connect(server_addr, Some(unknown)).await;
            let sent = keep_sending(&mut probe.framed).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let reason = read_reason(&mut probe.stage, &mut probe.image, &mut probe.framed, deadline).await;
            (sent, reason)
        },
    )
    .await;

    sent.expect("the client's input failed while the server refused the reconnect");
    // oracle: spec MS-RDPBCGR §3.3.5.7.1.1
    assert_reason(
        reason,
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerInsufficientPrivileges),
    );
}

/// Rejects every logon.
struct RejectingValidator;

#[async_trait::async_trait]
impl server::CredentialValidator for RejectingValidator {
    async fn validate(
        &self,
        _credentials: &server::Credentials,
    ) -> Result<server::CredentialDecision, server::CredentialValidationError> {
        Ok(server::CredentialDecision::Reject)
    }
}

/// The cookie the test server is configured with, as one a client was issued before it lost its connection.
fn issued_auto_reconnect_cookie() -> ServerAutoReconnect {
    ServerAutoReconnect {
        logon_id: 1,
        random_bits: [0x5a; 16],
    }
}

/// A cookie the test server never issued, as one issued before a server restarted.
fn stale_auto_reconnect_cookie() -> ServerAutoReconnect {
    ServerAutoReconnect {
        logon_id: 1,
        random_bits: [0x77; 16],
    }
}

/// A client that comes back with a cookie the server can't verify, such as one issued before the server restarted, logs
/// on with its credentials instead, and is sent a fresh cookie at activation like any other connection.
///
/// MS-RDPBCGR [3.3.5.3.11] Processing Client Info PDU: "If logon with the cookie fails, the credentials supplied in the
/// Client Info PDU SHOULD be used".
///
/// [3.3.5.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/ef9db6a5-36f4-4613-84b3-97501679d210
// oracle: spec MS-RDPBCGR §3.3.5.3.11
#[tokio::test]
async fn an_unverifiable_auto_reconnect_cookie_falls_back_to_a_normal_logon() {
    let admitted = with_auto_reconnect_server(false, async |server_addr, _cookie_handle, _display_tx| {
        let mut probe = CookieProbe::connect(server_addr, Some(stale_auto_reconnect_cookie())).await;
        let admitted = probe.cookie_within(Duration::from_secs(5)).await;
        probe.disconnect().await;
        admitted
    })
    .await;

    assert!(admitted, "the client logs on and receives a fresh cookie");
}

/// With a credential validator, a client whose cookie fails logs on when the validator accepts its Client Info
/// credentials.
/// MS-RDPBCGR [3.3.5.3.11] Processing Client Info PDU says the server SHOULD use them when the cookie fails.
///
/// The credentials aren't empty, so the validator accepts only the ones the client sent.
///
/// [3.3.5.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/ef9db6a5-36f4-4613-84b3-97501679d210
// oracle: spec MS-RDPBCGR §3.3.5.3.11
// oracle: mutant the fallback validating empty credentials instead of the client's
#[tokio::test]
async fn an_unverifiable_auto_reconnect_cookie_logs_on_with_credentials_the_validator_accepts() {
    let credentials = server::Credentials {
        username: "alice".into(),
        password: "secret".into(),
        domain: None,
    };
    let (mut server, display_tx) = auto_reconnect_server(false);
    server.set_credentials(Some(credentials.clone()));
    server.set_credential_validator(Some(Arc::new(server::ExactMatchCredentialValidator::new(
        credentials.clone(),
    ))));
    let client_config = connector::Config {
        credentials: connector::Credentials::UsernamePassword {
            username: credentials.username.clone(),
            password: credentials.password.clone(),
        },
        ..default_client_config()
    };

    let admitted = with_server(
        server,
        display_tx,
        async |server_addr, _cookie_handle, _server_handle, _display_tx| {
            let mut probe =
                CookieProbe::connect_with(server_addr, client_config, Some(stale_auto_reconnect_cookie())).await;
            let admitted = probe.cookie_within(Duration::from_secs(5)).await;
            probe.disconnect().await;
            admitted
        },
    )
    .await;

    assert!(admitted, "the validator accepts the credentials, so the client logs on");
}

/// The same under NLA: CredSSP with HYBRID_EX runs the credential validator on the delegated credentials before the
/// cookie is read, and a cookie that then fails doesn't run it again.
/// The client still logs on, as MS-RDPBCGR [3.3.5.3.11] Processing Client Info PDU asks when the cookie fails.
///
/// [3.3.5.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/ef9db6a5-36f4-4613-84b3-97501679d210
#[tokio::test]
async fn an_unverifiable_auto_reconnect_cookie_logs_on_after_nla() {
    let (mut server, display_tx) = hybrid_server();
    server.set_auto_reconnect_cookie(Some(issued_auto_reconnect_cookie()));
    let calls = Arc::new(StdMutex::new(Vec::new()));
    server.set_credential_validator(Some(Arc::new(RecordingCredentialValidator(Arc::clone(&calls)))));

    let admitted = with_server(
        server,
        display_tx,
        async |server_addr, _cookie_handle, _server_handle, _display_tx| {
            let mut probe =
                CookieProbe::connect_with(server_addr, hybrid_client_config(), Some(stale_auto_reconnect_cookie()))
                    .await;
            let admitted = probe.cookie_within(Duration::from_secs(5)).await;
            probe.disconnect().await;
            admitted
        },
    )
    .await;

    // oracle: spec MS-RDPBCGR §3.3.5.3.11
    assert!(admitted, "the client logs on after NLA and receives a fresh cookie");
    // oracle: mutant the fallback running the validator again after HYBRID_EX
    assert_eq!(
        *calls.lock().unwrap(),
        [(HYBRID_USER.to_owned(), Some(server::CredentialOrigin::CredSspDelegated))],
        "the validator runs once, during CredSSP"
    );
}

/// The same under plain HYBRID, which FreeRDP before 3.32 negotiates by default: CredSSP leaves the credential validator
/// to the cookie, so when the cookie fails it runs once, on the credentials CredSSP delegated, with their origin.
/// The client logs on, as MS-RDPBCGR [3.3.5.3.11] Processing Client Info PDU asks when the cookie fails.
///
/// The IronRDP client always offers HYBRID_EX, so the connection goes through [`relay_without_hybrid_ex`], and the
/// server selects plain HYBRID.
///
/// [3.3.5.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/ef9db6a5-36f4-4613-84b3-97501679d210
#[tokio::test]
async fn an_unverifiable_auto_reconnect_cookie_logs_on_with_the_delegated_credentials_under_plain_hybrid() {
    let (mut server, display_tx) = hybrid_server();
    server.set_auto_reconnect_cookie(Some(issued_auto_reconnect_cookie()));
    let calls = Arc::new(StdMutex::new(Vec::new()));
    server.set_credential_validator(Some(Arc::new(RecordingCredentialValidator(Arc::clone(&calls)))));

    let (admitted, rewritten) = with_server(
        server,
        display_tx,
        async |server_addr, _cookie_handle, _server_handle, _display_tx| {
            let (relay_addr, rewritten) = relay_without_hybrid_ex(server_addr).await;
            let mut probe =
                CookieProbe::connect_with(relay_addr, hybrid_client_config(), Some(stale_auto_reconnect_cookie()))
                    .await;
            let admitted = probe.cookie_within(Duration::from_secs(5)).await;
            probe.disconnect().await;
            (admitted, rewritten.load(Ordering::Relaxed))
        },
    )
    .await;

    assert!(
        rewritten,
        "the relay did not clear HYBRID_EX from the Connection Request"
    );
    // oracle: spec MS-RDPBCGR §3.3.5.3.11
    assert!(
        admitted,
        "the client logs on under plain HYBRID and receives a fresh cookie"
    );
    // oracle: mutant the acceptor dropping a cookie attempt's delegated credentials before the server takes them
    // oracle: mutant the fallback validating the Client Info credentials instead of the delegated ones
    assert_eq!(
        *calls.lock().unwrap(),
        [(HYBRID_USER.to_owned(), Some(server::CredentialOrigin::CredSspDelegated))],
        "the validator runs once, on the credentials CredSSP delegated"
    );
}

/// Relays one connection to `server_addr` with `PROTOCOL_HYBRID_EX` cleared in the client's X.224 Connection Request,
/// so a server that offers both CredSSP protocols selects plain HYBRID.
///
/// The Connection Request is the client's first TPKT and goes out before the security upgrade, so everything after it
/// is copied unchanged. The returned flag is set once a request that offered HYBRID_EX has been sent on without it.
async fn relay_without_hybrid_ex(server_addr: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind the relay");
    let relay_addr = listener.local_addr().expect("relay address");
    let rewritten = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&rewritten);
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.expect("accept the client");
        let mut server = TcpStream::connect(server_addr).await.expect("connect to the server");

        let mut request = vec![0; 4];
        client.read_exact(&mut request).await.expect("read the TPKT header");
        request.resize(usize::from(u16::from_be_bytes([request[2], request[3]])), 0);
        client
            .read_exact(&mut request[4..])
            .await
            .expect("read the Connection Request");
        let mut decoded = decode::<X224<pdu::nego::ConnectionRequest>>(&request)
            .expect("decode the Connection Request")
            .0;
        let offered = decoded.protocol.contains(pdu::nego::SecurityProtocol::HYBRID_EX);
        decoded.protocol.remove(pdu::nego::SecurityProtocol::HYBRID_EX);
        let request = encode_vec(&X224(decoded)).expect("encode the Connection Request");
        server.write_all(&request).await.expect("send the Connection Request");
        flag.store(offered, Ordering::Relaxed);

        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
    });
    (relay_addr, rewritten)
}

/// A credential validator that accepts every call and records the user name, with the origin when the server passes one
/// through [`validate_received`].
///
/// [`validate_received`]: server::CredentialValidator::validate_received
struct RecordingCredentialValidator(ValidatorCalls);

/// Each call a [`RecordingCredentialValidator`] saw, as the user name and the origin when the server passed one.
type ValidatorCalls = Arc<StdMutex<Vec<(String, Option<server::CredentialOrigin>)>>>;

#[async_trait::async_trait]
impl server::CredentialValidator for RecordingCredentialValidator {
    async fn validate(
        &self,
        credentials: &server::Credentials,
    ) -> Result<server::CredentialDecision, server::CredentialValidationError> {
        self.0.lock().unwrap().push((credentials.username.clone(), None));
        Ok(server::CredentialDecision::Accept)
    }

    async fn validate_received(
        &self,
        credentials: &server::Credentials,
        origin: server::CredentialOrigin,
    ) -> Result<server::CredentialDecision, server::CredentialValidationError> {
        self.0
            .lock()
            .unwrap()
            .push((credentials.username.clone(), Some(origin)));
        Ok(server::CredentialDecision::Accept)
    }
}

/// Falling back to a normal logon doesn't skip the credential validator.
/// When it rejects the Client Info credentials, the connection is refused.
// oracle: mutant the fallback admits a client whose credentials the validator rejects
#[tokio::test]
async fn an_unverifiable_auto_reconnect_cookie_is_refused_when_the_validator_rejects_the_credentials() {
    let (mut server, display_tx) = auto_reconnect_server(false);
    server.set_credential_validator(Some(Arc::new(server::ExactMatchCredentialValidator::new(
        server::Credentials {
            username: "someone-else".into(),
            password: "other".into(),
            domain: None,
        },
    ))));

    let ended = with_server(
        server,
        display_tx,
        async |server_addr, _cookie_handle, _server_handle, _display_tx| {
            let mut probe = CookieProbe::connect(server_addr, Some(stale_auto_reconnect_cookie())).await;
            probe.watch_for_cookie(Duration::from_secs(5)).await.is_err()
        },
    )
    .await;

    assert!(ended, "the server ends the connection");
}

/// With a connection binder, the server refuses every auto-reconnect attempt, whether its cookie verifies or not,
/// because the acceptor skips capability-exchange binding for one, so admitting it would start a session no binder
/// bound.
/// The validator accepts the client's credentials, so nothing else refuses a fallback logon.
// oracle: mutant a server with a connection binder admitting an auto-reconnect attempt it never binds
#[rstest::rstest]
#[case::stale_cookie(stale_auto_reconnect_cookie())]
#[case::verified_cookie(issued_auto_reconnect_cookie())]
#[tokio::test]
async fn an_auto_reconnect_attempt_is_refused_with_a_connection_binder(#[case] cookie: ServerAutoReconnect) {
    let (mut server, display_tx) = auto_reconnect_server(false);
    let _bound_tx = install_test_binder(&mut server);

    // The run is bounded, and running out of time counts as admitted, so a server that admits the attempt and then
    // doesn't stop on `Quit` still fails the test.
    let ended = tokio::time::timeout(
        Duration::from_secs(20),
        with_server(
            server,
            display_tx,
            async |server_addr, _cookie_handle, _server_handle, _display_tx| {
                let mut probe = CookieProbe::connect(server_addr, Some(cookie)).await;
                probe.watch_for_cookie(Duration::from_secs(5)).await.is_err()
            },
        ),
    )
    .await
    .unwrap_or(false);

    assert!(ended, "the server ends the connection instead of admitting it");
}

/// Gives `server` a credential validator that accepts the test client's credentials and a [`TestBinder`], and returns
/// the sender that feeds the bound display.
///
/// The caller keeps the sender for as long as a bound session should run: Once it drops, the bound display's updates
/// end and the server closes the session.
fn install_test_binder(server: &mut RdpServer) -> UnboundedSender<DisplayUpdate> {
    server.set_credential_validator(Some(Arc::new(server::ExactMatchCredentialValidator::new(
        server::Credentials {
            username: USERNAME.into(),
            password: PASSWORD.into(),
            domain: None,
        },
    ))));
    let (bound_tx, bound_rx) = mpsc::unbounded_channel();
    server.set_connection_binder(Some(Arc::new(TestBinder(Arc::new(Mutex::new(bound_rx))))));
    bound_tx
}

/// A connection binder that hands every connection the test display and input handler.
struct TestBinder(DisplayUpdatesRx);

#[async_trait::async_trait]
impl server::ConnectionBinder for TestBinder {
    async fn bind_connection(
        &self,
        _credentials: &server::Credentials,
        _desktop_size: DesktopSize,
    ) -> ServerResult<server::BoundConnection> {
        Ok(server::BoundConnection {
            display: Box::new(TestDisplay {
                rx: Arc::clone(&self.0),
                offers_display_control: true,
            }),
            input: Box::new(TestInputHandler),
        })
    }
}

/// A server with a connection binder sends no auto-reconnect cookie at activation, when the embedder issues one, or in
/// the hourly update, because it refuses every auto-reconnect attempt, so a client's reconnect is an ordinary logon
/// that the binder handles.
///
/// The hour passes on tokio's paused clock once the connection is up, as in the hourly update tests.
// oracle: mutant a server with a connection binder issuing a cookie it will always refuse, on any of the three paths
#[tokio::test]
async fn a_server_with_a_connection_binder_issues_no_auto_reconnect_cookie() {
    let (mut server, display_tx) = auto_reconnect_server(false);
    let _bound_tx = install_test_binder(&mut server);

    let (at_activation, issued, hourly) = with_server(
        server,
        display_tx,
        async |server_addr, cookie_handle, _server_handle, _display_tx| {
            let mut probe = CookieProbe::connect(server_addr, None).await;
            let at_activation = probe.watch_for_cookie(Duration::from_secs(1)).await;

            cookie_handle
                .set(Some(ServerAutoReconnect {
                    logon_id: 1,
                    random_bits: [0x66; 16],
                }))
                .expect("issue the cookie");
            let issued = probe.watch_for_cookie(Duration::from_secs(1)).await;

            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
            let hourly = probe.watch_for_cookie(Duration::from_secs(30)).await;

            probe.disconnect().await;
            (at_activation, issued, hourly)
        },
    )
    .await;

    assert_eq!(
        at_activation,
        Ok(false),
        "the client logs on and is bound, and gets no cookie"
    );
    assert_eq!(issued, Ok(false), "a cookie the embedder issues is not sent");
    assert_eq!(hourly, Ok(false), "the hourly update sends no cookie");
}

/// On request, a vouch belongs to the connection that was current when the embedder sent
/// it. One the server never read before that connection was replaced must not give the
/// replacement a cookie, because the replacement has proved nothing. The server is driven the
/// way an embedder drives it, with the vouch queued before the next connection is served.
#[tokio::test]
async fn a_vouch_for_a_replaced_connection_does_not_reach_its_replacement() {
    let (mut server, _display_tx) = auto_reconnect_server(true);
    let cookie_handle = server.auto_reconnect_cookie_handle();
    cookie_handle
        .set(Some(ServerAutoReconnect {
            logon_id: 1,
            random_bits: [0x66; 16],
        }))
        .expect("queue the stale vouch");

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind listener");
    let server_addr = listener.local_addr().expect("listener address");

    let local = tokio::task::LocalSet::new();
    let (stale_vouch_reached_it, fresh_vouch_reached_it) = local
        .run_until(async move {
            let server = tokio::task::spawn_local(async move {
                let (stream, _) = listener.accept().await.expect("accept connection");
                Box::pin(server.run_connection(stream)).await.unwrap();
            });

            let client = tokio::task::spawn_local(async move {
                let mut probe = CookieProbe::connect(server_addr, None).await;
                let stale = probe.cookie_within(Duration::from_secs(1)).await;
                cookie_handle
                    .set(Some(ServerAutoReconnect {
                        logon_id: 1,
                        random_bits: [0x67; 16],
                    }))
                    .expect("vouch for the connection");
                let fresh = probe.cookie_within(Duration::from_secs(5)).await;
                probe.disconnect().await;
                (stale, fresh)
            });

            // The server task waits for the client's connection, so a client that fails before it connects must end
            // the test instead of leaving it waiting on the server.
            let ((), client) = tokio::try_join!(server, client).expect("server and client tasks");
            client
        })
        .await;

    assert!(
        !stale_vouch_reached_it,
        "a vouch queued for a connection that is gone must not reach its replacement"
    );
    assert!(
        fresh_vouch_reached_it,
        "a vouch sent for the live connection still reaches it"
    );
}

#[expect(
    deprecated,
    reason = "a `Config` literal must name every field, including the deprecated one"
)]
pub(super) fn default_client_config() -> connector::Config {
    connector::Config {
        desktop_size: DesktopSize {
            width: DESKTOP_WIDTH,
            height: DESKTOP_HEIGHT,
        },
        monitor_layout: None,
        desktop_scale_factor: 0, // Default to 0 per FreeRDP
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: connector::Credentials::UsernamePassword {
            username: USERNAME.into(),
            password: PASSWORD.into(),
        },
        domain: None,
        client_build: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .map(|version| version.major * 100 + version.minor * 10 + version.patch)
            .unwrap_or(0)
            .try_into()
            .unwrap(),
        client_name: "ironrdp".into(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: "".into(),
        bitmap: None,
        dig_product_id: "".into(),
        // NOTE: hardcode this value like in freerdp
        // https://github.com/FreeRDP/FreeRDP/blob/4e24b966c86fdf494a782f0dfcfc43a057a2ea60/libfreerdp/core/settings.c#LL49C34-L49C70
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        #[cfg(windows)]
        platform: MajorPlatformType::WINDOWS,
        #[cfg(target_os = "macos")]
        platform: MajorPlatformType::MACINTOSH,
        #[cfg(target_os = "ios")]
        platform: MajorPlatformType::IOS,
        #[cfg(target_os = "linux")]
        platform: MajorPlatformType::UNIX,
        #[cfg(target_os = "android")]
        platform: MajorPlatformType::ANDROID,
        #[cfg(target_os = "freebsd")]
        platform: MajorPlatformType::UNIX,
        #[cfg(target_os = "dragonfly")]
        platform: MajorPlatformType::UNIX,
        #[cfg(target_os = "openbsd")]
        platform: MajorPlatformType::UNIX,
        #[cfg(target_os = "netbsd")]
        platform: MajorPlatformType::UNIX,
        minor_platform: MinorPlatformType::UNSPECIFIED,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: true,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        license_cache: None,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: gcc::RdpVersion::V5_PLUS,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        dynamic_time_zone: None,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
    }
}

/// Drive a real client through the full handshake against `server_addr`
/// (TLS upgrade, CredSSP, finalization) and return its open transport and the
/// connection result. `make_connector` receives the client's local address.
async fn connect_client(
    server_addr: SocketAddr,
    make_connector: impl FnOnce(SocketAddr) -> connector::ClientConnector,
) -> (Framed<TokioStream<TlsStream<TcpStream>>>, connector::ConnectionResult) {
    connect_client_with(server_addr, make_connector, |stream| stream)
        .await
        .expect("finalize connection")
}

/// Connects like [`connect_client`], with the TLS stream wrapped by `wrap`.
async fn connect_client_with<S>(
    server_addr: SocketAddr,
    make_connector: impl FnOnce(SocketAddr) -> connector::ClientConnector,
    wrap: impl FnOnce(TlsStream<TcpStream>) -> S,
) -> connector::ConnectorResult<(Framed<TokioStream<S>>, connector::ConnectionResult)>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    // Boxed, so the futures of the tests that connect stay under `clippy::large_futures`.
    let client = Box::pin(UpgradedClient::connect(server_addr, make_connector)).await;
    Box::pin(client.finalize_result(wrap)).await
}

/// Connects like [`connect_client`], on a TCP connection the caller made.
async fn connect_client_on<S>(
    tcp_stream: TcpStream,
    make_connector: impl FnOnce(SocketAddr) -> connector::ClientConnector,
    wrap: impl FnOnce(TlsStream<TcpStream>) -> S,
) -> (Framed<TokioStream<S>>, connector::ConnectionResult)
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    // Boxed, so the futures of the tests that connect stay under `clippy::large_futures`.
    let client = Box::pin(UpgradedClient::connect_on(tcp_stream, make_connector)).await;
    Box::pin(client.finalize(wrap)).await
}

/// How long a test client waits for the server through each part of its handshake: the X.224 negotiation and the
/// TLS upgrade, then the rest of the connection sequence.
///
/// A connection whose server side is gone without the client hearing of it would otherwise leave the client waiting
/// forever. On Windows that happens on loopback under heavy connection churn: the server's end of a new connection is
/// reset, or its packets are dropped, while the client's end stays open. Each part takes milliseconds when the server
/// answers.
const CLIENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a whole client and server session of a test may take, handshake included, before the test fails instead of
/// waiting on.
///
/// It leaves room for both parts of the client's handshake to reach [`CLIENT_HANDSHAKE_TIMEOUT`], so a stalled
/// handshake fails with its own message.
const SESSION_TIMEOUT: Duration = Duration::from_secs(90);

/// A client that has done X.224 and the TLS upgrade, and not yet the rest of
/// the connection sequence.
struct UpgradedClient {
    client_addr: SocketAddr,
    connector: connector::ClientConnector,
    upgraded: ironrdp_async::Upgraded,
    stream: TlsStream<TcpStream>,
    server_public_key: Vec<u8>,
}

#[tokio::test]
async fn pending_session_exposes_delegated_identity_before_session_start() {
    // oracle: spec MS-CSSP §2.2.1.2.1, §3.1.5
    // oracle: mutant dropping or corrupting the delegated identity in pending-session construction or access.
    let identity = test_tls_identity();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(identity.make_acceptor().unwrap(), identity.pub_key)
        .with_no_input()
        .with_no_display()
        .build();
    server.set_credentials(Some(server::Credentials {
        username: "alice".to_owned(),
        password: "secret".to_owned(),
        domain: Some("CORP".to_owned()),
    }));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let server_addr = listener.local_addr().unwrap();
    let server_handshake = async {
        let (stream, _) = listener.accept().await.unwrap();
        let pending = server.run_connection_handshake(stream).await.unwrap();
        let identity = pending.captured_identity().expect("CredSSP identity captured");
        assert_eq!(
            identity.username,
            connector::sspi::Username::new("ALICE", Some("CORP")).unwrap()
        );
        assert_eq!(identity.password.expose_secret(), "secret");
        drop(pending);
    };
    let client_handshake = async {
        let client = Box::pin(UpgradedClient::connect(server_addr, |client_addr| {
            connector::ClientConnector::new(
                connector::Config {
                    credentials: connector::Credentials::UsernamePassword {
                        username: "ALICE".to_owned(),
                        password: "secret".to_owned(),
                    },
                    domain: Some("CORP".to_owned()),
                    ..default_client_config()
                },
                client_addr,
            )
        }))
        .await;
        let mut framed = ironrdp_tokio::TokioFramed::new(client.stream);
        let result = Box::pin(ironrdp_async::connect_finalize(
            client.upgraded,
            client.connector,
            &mut framed,
            &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
            "localhost".into(),
            client.server_public_key,
            None,
        ))
        .await;
        assert!(
            result.is_err(),
            "dropping the pending session must prevent session finalization"
        );
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        Box::pin(async {
            tokio::join!(server_handshake, client_handshake);
        }),
    )
    .await
    .expect("managed-TLS CredSSP handshake completed");
}

#[tokio::test]
async fn hybrid_ex_handshake_preserves_early_authorization_across_validator_change() {
    // oracle: RdpServer::run_connection_handshake rustdoc describes this policy snapshot.
    // oracle: MS-RDPBCGR §3.3.5.10.2 requires HYBRID_EX early authorization.
    // oracle: mutant revalidating HYBRID_EX credentials during `run_connection_session` after early authorization succeeded.
    let identity = test_tls_identity();
    let accepted_creds = server::Credentials {
        username: "alice".to_owned(),
        password: "secret".to_owned(),
        domain: Some("CORP".to_owned()),
    };
    let rejected_creds = server::Credentials {
        username: "bob".to_owned(),
        password: "other".to_owned(),
        domain: Some("CORP".to_owned()),
    };
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(identity.make_acceptor().unwrap(), identity.pub_key)
        .with_no_input()
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .with_credential_validator(Some(Arc::new(server::ExactMatchCredentialValidator::new(
            accepted_creds.clone(),
        ))))
        .build();
    server.set_credentials(Some(accepted_creds));
    let ev = server.event_sender().clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let server_addr = listener.local_addr().unwrap();
    let server_flow = async {
        let (stream, _) = listener.accept().await.unwrap();
        let pending = server.run_connection_handshake(stream).await.unwrap();
        server.set_credential_validator(Some(Arc::new(server::ExactMatchCredentialValidator::new(
            rejected_creds,
        ))));
        Box::pin(server.run_connection_session(pending)).await.unwrap();
    };
    let client_flow = async {
        let (mut framed, _connection_result) = Box::pin(connect_client_with(
            server_addr,
            |client_addr| {
                connector::ClientConnector::new(
                    connector::Config {
                        credentials: connector::Credentials::UsernamePassword {
                            username: "alice".to_owned(),
                            password: "secret".to_owned(),
                        },
                        domain: Some("CORP".to_owned()),
                        ..default_client_config()
                    },
                    client_addr,
                )
            },
            |stream| stream,
        ))
        .await
        .expect("HYBRID_EX session finalized despite validator change after handshake");
        ev.send(ServerEvent::Quit("bye".into())).unwrap();
        while framed.read_pdu().await.is_ok() {}
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        Box::pin(async {
            tokio::join!(server_flow, client_flow);
        }),
    )
    .await
    .expect("HYBRID_EX staged session completed");
}

impl UpgradedClient {
    /// Connects to `server_addr` up to the TLS upgrade. `make_connector` receives
    /// the client's local address.
    async fn connect(
        server_addr: SocketAddr,
        make_connector: impl FnOnce(SocketAddr) -> connector::ClientConnector,
    ) -> Self {
        let tcp_stream = TcpStream::connect(server_addr).await.expect("TCP connect");
        Self::connect_on(tcp_stream, make_connector).await
    }

    /// Connects like [`Self::connect`], on a TCP connection the caller made.
    async fn connect_on(
        tcp_stream: TcpStream,
        make_connector: impl FnOnce(SocketAddr) -> connector::ClientConnector,
    ) -> Self {
        let client_addr = tcp_stream.local_addr().expect("local_addr");
        let mut framed = ironrdp_tokio::TokioFramed::new(tcp_stream);
        let mut connector = make_connector(client_addr);
        let (should_upgrade, stream, tls_cert) = tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, async {
            let should_upgrade = ironrdp_async::connect_begin(&mut framed, &mut connector)
                .await
                .expect("begin connection");
            let initial_stream = framed.into_inner_no_leftover();
            let (stream, tls_cert) = ironrdp_tls::upgrade_with_certificate_validation(
                initial_stream,
                "localhost",
                ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
            )
            .await
            .expect("TLS upgrade");
            (should_upgrade, stream, tls_cert)
        })
        .await
        .expect("the server neither took the client through the TLS upgrade nor closed the connection");
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .expect("extract server public key")
            .to_owned();
        Self {
            client_addr,
            connector,
            upgraded,
            stream,
            server_public_key,
        }
    }

    /// Completes the connection sequence, over the TLS stream wrapped by `wrap`.
    async fn finalize<S>(
        self,
        wrap: impl FnOnce(TlsStream<TcpStream>) -> S,
    ) -> (Framed<TokioStream<S>>, connector::ConnectionResult)
    where
        S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
    {
        self.finalize_result(wrap).await.expect("finalize connection")
    }

    async fn finalize_result<S>(
        self,
        wrap: impl FnOnce(TlsStream<TcpStream>) -> S,
    ) -> connector::ConnectorResult<(Framed<TokioStream<S>>, connector::ConnectionResult)>
    where
        S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
    {
        let mut upgraded_framed = ironrdp_tokio::TokioFramed::new(wrap(self.stream));
        let mut network_client = ironrdp_tokio::reqwest::ReqwestNetworkClient::new();
        let finalize = Box::pin(ironrdp_async::connect_finalize(
            self.upgraded,
            self.connector,
            &mut upgraded_framed,
            &mut network_client,
            "localhost".into(),
            self.server_public_key,
            None,
        ));
        let connection_result = tokio::time::timeout(CLIENT_HANDSHAKE_TIMEOUT, finalize)
            .await
            .expect("the server neither finished the connection sequence nor closed the connection")
            .and_then(connector::ConnectionOutcome::into_connected)?;
        Ok((upgraded_framed, connection_result))
    }
}

/// Waits until at least `bytes` of server data wait unread on `tcp`. With
/// small socket buffers, a server write larger than the buffers is then in
/// progress and stays pending while the client does not read.
async fn wait_until_unread(tcp: &TcpStream, bytes: usize) {
    let mut buf = vec![0u8; bytes];
    tokio::time::timeout(Duration::from_secs(10), async {
        while tcp.peek(&mut buf).await.expect("peek") < bytes {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server's large write did not start");
}

async fn read_heartbeat<S>(
    framed: &mut Framed<TokioStream<S>>,
    message_channel_id: u16,
) -> pdu::rdp::heartbeat::HeartbeatPdu
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    loop {
        let (_, frame) = framed.read_pdu().await.expect("read server PDU");
        if let Ok(indication) = pdu::mcs::decode_send_data_indication(&frame)
            && indication.channel_id == message_channel_id
            && let Ok(heartbeat) = decode::<pdu::rdp::heartbeat::HeartbeatPdu>(indication.user_data)
        {
            return heartbeat;
        }
    }
}

/// Reads server PDUs until an RTT Measure Request ([MS-RDPBCGR] 2.2.14.1.1) comes on the message channel, and returns
/// its sequence number.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
async fn read_rtt_request<S>(framed: &mut Framed<TokioStream<S>>, message_channel_id: u16) -> u16
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    loop {
        let (_, frame) = framed.read_pdu().await.expect("read server PDU");
        if let Ok(indication) = pdu::mcs::decode_send_data_indication(&frame)
            && indication.channel_id == message_channel_id
            && let Ok(request) = decode::<pdu::rdp::autodetect::AutoDetectReqPdu>(indication.user_data)
            && let pdu::rdp::autodetect::AutoDetectRequest::RttRequest { sequence_number, .. } = request.request
        {
            return sequence_number;
        }
    }
}

struct WriteGate<S> {
    inner: S,
    paused: Arc<AtomicBool>,
    blocked: Arc<AtomicBool>,
    unpaused: Arc<tokio::sync::Notify>,
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteGate<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteGate<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.paused.load(Ordering::Acquire) {
            this.blocked.store(true, Ordering::Release);
            let notified = this.unpaused.notified();
            tokio::pin!(notified);
            let _ = notified.poll(cx);
            if this.paused.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

// oracle: spec MS-RDPBCGR §1.3.10, §2.2.16.1
#[tokio::test]
async fn idle_heartbeats_continue_after_a_queued_heartbeat_is_written() {
    let (mut server, _display_tx) = hybrid_server();
    server.enable_heartbeat(server::heartbeat::HeartbeatConfig {
        period_secs: 1,
        warning_count: 3,
        reconnect_count: 5,
    });
    let handle = server.handle().clone();
    let rewritten = Arc::new(AtomicBool::new(false));

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        Duration::from_secs(15),
        local.run_until(async {
            let server_task = tokio::task::spawn_local(async move { server.run().await });
            let addr = handle
                .local_addr()
                .await
                .expect("local address")
                .expect("listener bound");
            let (mut framed, result) = connect_client_with(
                addr,
                |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
                |stream| HeartbeatCapabilityRewrite {
                    inner: stream,
                    rewritten: Arc::clone(&rewritten),
                    replacement: None,
                },
            )
            .await
            .expect("connect");
            assert!(rewritten.load(Ordering::Relaxed), "heartbeat support was advertised");
            let channel_id = result.message_channel_id.expect("message channel");

            let first = read_heartbeat(&mut framed, channel_id).await;
            assert_eq!((first.period, first.count1, first.count2), (1, 3, 5));
            tokio::time::timeout(Duration::from_millis(3500), async {
                let second = read_heartbeat(&mut framed, channel_id).await;
                assert_eq!((second.period, second.count1, second.count2), (1, 3, 5));
                let third = read_heartbeat(&mut framed, channel_id).await;
                assert_eq!((third.period, third.count1, third.count2), (1, 3, 5));
            })
            .await
            .expect("heartbeats continue at the configured cadence");
            server_task.abort();
        }),
    )
    .await
    .expect("heartbeat test finished");
}

// oracle: spec MS-RDPBCGR §1.3.9 (Continuous Auto-Detection: the server sends RTT Measure Requests after the connection
// sequence), §2.2.14.1.1 (each request carries a sequence number)
// oracle: mutant sending probes only for the application's `AutoDetectRttRequest` event, or the same sequence number
// twice
#[tokio::test]
async fn a_server_that_enables_rtt_probes_sends_them_without_events() {
    let (mut server, _display_tx) = hybrid_server();
    server.enable_autodetect();
    server.enable_rtt_probes(Duration::from_millis(100));
    let handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        Duration::from_secs(15),
        local.run_until(async {
            let server_task = tokio::task::spawn_local(async move { server.run().await });
            let addr = handle
                .local_addr()
                .await
                .expect("local address")
                .expect("listener bound");
            let (mut framed, result) = connect_client_with(
                addr,
                |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
                |stream| stream,
            )
            .await
            .expect("connect");
            let channel_id = result.message_channel_id.expect("message channel");

            let first = tokio::time::timeout(Duration::from_secs(3), read_rtt_request(&mut framed, channel_id))
                .await
                .expect("a probe arrives although the application sent no event");
            let second = tokio::time::timeout(Duration::from_secs(3), read_rtt_request(&mut framed, channel_id))
                .await
                .expect("the next probe arrives");
            assert_ne!(first, second, "each probe has its own sequence number");
            server_task.abort();
        }),
    )
    .await
    .expect("RTT probe test finished");
}

// oracle: mutant starting the probe timer without `enable_rtt_probes`, which sends probes the application did not ask
// for
#[tokio::test]
async fn a_server_without_rtt_probes_sends_none_on_its_own() {
    let (mut server, _display_tx) = hybrid_server();
    server.enable_autodetect();
    let handle = server.handle().clone();

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        Duration::from_secs(15),
        local.run_until(async {
            let server_task = tokio::task::spawn_local(async move { server.run().await });
            let addr = handle
                .local_addr()
                .await
                .expect("local address")
                .expect("listener bound");
            let (mut framed, result) = connect_client_with(
                addr,
                |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
                |stream| stream,
            )
            .await
            .expect("connect");
            let channel_id = result.message_channel_id.expect("message channel");

            // The probe interval of the test above is 100 ms, so a window of seven of them is long enough to see one.
            let probe =
                tokio::time::timeout(Duration::from_millis(700), read_rtt_request(&mut framed, channel_id)).await;
            assert!(
                probe.is_err(),
                "a probe arrived with no event and no probe interval: {probe:?}"
            );
            server_task.abort();
        }),
    )
    .await
    .expect("no-probe test finished");
}

// oracle: spec MS-RDPBCGR §1.3.10, §2.2.16.1
#[tokio::test]
async fn stalled_writes_do_not_emit_redundant_or_burst_heartbeats() {
    let (mut server, display_tx) = hybrid_server();
    server.enable_heartbeat(server::heartbeat::HeartbeatConfig {
        period_secs: 1,
        warning_count: 3,
        reconnect_count: 5,
    });
    let paused = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(AtomicBool::new(false));
    let unpaused = Arc::new(tokio::sync::Notify::new());
    let rewritten = Arc::new(AtomicBool::new(false));
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let gated_server_stream = WriteGate {
        inner: server_stream,
        paused: Arc::clone(&paused),
        blocked: Arc::clone(&blocked),
        unpaused: Arc::clone(&unpaused),
    };

    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        Box::pin(local.run_until(async {
            let server_task = tokio::task::spawn_local(async move { server.run_connection(gated_server_stream).await });
            let client_addr = SocketAddr::from(([127, 0, 0, 1], 40_000));
            let mut initial_framed = ironrdp_tokio::TokioFramed::new(client_stream);
            let mut connector = connector::ClientConnector::new(hybrid_client_config(), client_addr);
            let should_upgrade = ironrdp_async::connect_begin(&mut initial_framed, &mut connector)
                .await
                .expect("begin connection");
            let initial_stream = initial_framed.into_inner_no_leftover();
            let (tls_stream, tls_cert) = ironrdp_tls::upgrade_with_certificate_validation(
                initial_stream,
                "localhost",
                ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
            )
            .await
            .expect("TLS upgrade");
            let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
            let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
                .expect("extract server public key")
                .to_owned();
            let mut framed = ironrdp_tokio::TokioFramed::new(HeartbeatCapabilityRewrite {
                inner: tls_stream,
                rewritten: Arc::clone(&rewritten),
                replacement: None,
            });
            let result = Box::pin(ironrdp_async::connect_finalize(
                upgraded,
                connector,
                &mut framed,
                &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                "localhost".into(),
                server_public_key,
                None,
            ))
            .await
            .and_then(connector::ConnectionOutcome::into_connected)
            .expect("finalize connection");
            assert!(rewritten.load(Ordering::Relaxed), "heartbeat support was advertised");
            let channel_id = result.message_channel_id.expect("message channel");

            let first = read_heartbeat(&mut framed, channel_id).await;
            assert_eq!((first.period, first.count1, first.count2), (1, 3, 5));

            // Stall a non-heartbeat display update across a heartbeat tick: no Heartbeat PDU may be queued behind it,
            // and idle heartbeats must still resume afterward.
            blocked.store(false, Ordering::Release);
            paused.store(true, Ordering::Release);
            display_tx
                .send(DisplayUpdate::HidePointer)
                .expect("send pointer update");
            assert!(
                poll_until(|| blocked.load(Ordering::Acquire)).await,
                "display update write stalled at the gate"
            );
            tokio::time::sleep(Duration::from_millis(1300)).await;
            paused.store(false, Ordering::Release);
            unpaused.notify_waiters();

            let (action, _) = framed.read_pdu().await.expect("read pointer update");
            assert_eq!(action, pdu::Action::FastPath);
            assert!(
                tokio::time::timeout(Duration::from_millis(350), read_heartbeat(&mut framed, channel_id))
                    .await
                    .is_err(),
                "a Heartbeat PDU was queued behind an in-flight display update"
            );
            let resumed = tokio::time::timeout(Duration::from_millis(2500), read_heartbeat(&mut framed, channel_id))
                .await
                .expect("idle heartbeat resumed after traffic completed");
            assert_eq!((resumed.period, resumed.count1, resumed.count2), (1, 3, 5));

            // Stall a Heartbeat PDU itself past the next tick deadline: draining it must not emit an immediate second
            // Heartbeat PDU back-to-back.
            blocked.store(false, Ordering::Release);
            paused.store(true, Ordering::Release);
            assert!(
                poll_until(|| blocked.load(Ordering::Acquire)).await,
                "heartbeat write stalled at the gate"
            );
            tokio::time::sleep(Duration::from_millis(1300)).await;
            paused.store(false, Ordering::Release);
            unpaused.notify_waiters();

            let delayed = read_heartbeat(&mut framed, channel_id).await;
            assert_eq!((delayed.period, delayed.count1, delayed.count2), (1, 3, 5));
            assert!(
                tokio::time::timeout(Duration::from_millis(350), read_heartbeat(&mut framed, channel_id))
                    .await
                    .is_err(),
                "a second Heartbeat PDU burst immediately after the stalled heartbeat drained"
            );
            let steady = tokio::time::timeout(Duration::from_millis(1600), read_heartbeat(&mut framed, channel_id))
                .await
                .expect("steady heartbeat cadence resumed");
            assert_eq!((steady.period, steady.count1, steady.count2), (1, 3, 5));

            server_task.abort();
        })),
    )
    .await
    .expect("stalled heartbeat test finished");
}

/// Input from the client is handled while the server is in a long write: a
/// large EGFX batch to a client that does not read stays in the socket.
// oracle: regression #2310
#[tokio::test]
async fn input_is_handled_while_a_large_write_is_pending() {
    struct MouseRecorder(UnboundedSender<MouseEvent>);

    impl RdpServerInputHandler for MouseRecorder {
        fn keyboard(&mut self, _: KeyboardEvent) {}
        fn mouse(&mut self, event: MouseEvent) {
            let _ = self.0.send(event);
        }
    }

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let (mouse_tx, mut mouse_rx) = mpsc::unbounded_channel();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(MouseRecorder(mouse_tx))
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });
            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;
                // A small receive buffer, so that the server's write stays pending.
                let socket = tokio::net::TcpSocket::new_v4().expect("socket");
                socket.set_recv_buffer_size(4096).expect("SO_RCVBUF");
                let tcp_stream = socket.connect(server_addr).await.expect("TCP connect");
                let (mut framed, _) = connect_client_on(
                    tcp_stream,
                    |client_addr| {
                        connector::ClientConnector::new(default_client_config(), client_addr)
                            .with_static_channel(DrdynvcClient::new())
                    },
                    |stream| stream,
                )
                .await;

                // 16 MiB on the DRDYNVC channel, more than the socket buffers hold.
                // The client does not read it.
                ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                    messages: vec![SvcMessage::from(vec![0u8; 16 * 1024 * 1024])],
                }))
                .unwrap();
                wait_until_unread(framed.get_inner().0.get_ref().0, 2048).await;

                let input = pdu::input::fast_path::FastPathInput::new(vec![
                    pdu::input::fast_path::FastPathInputEvent::MouseEvent(pdu::input::MousePdu {
                        flags: pdu::input::mouse::PointerFlags::MOVE,
                        number_of_wheel_rotation_units: 0,
                        x_position: 12,
                        y_position: 34,
                    }),
                ])
                .expect("one event");
                framed
                    .write_all(&encode_vec(&input).expect("encode input"))
                    .await
                    .expect("write input");
                let handled = tokio::time::timeout(Duration::from_secs(2), mouse_rx.recv()).await;
                drop(framed);
                ev.send(ServerEvent::Quit("bye".into())).unwrap();
                handled
            });
            let handled = client.await.expect("client");
            server_task.abort();
            let event = handled
                .expect("input handled while the write is pending")
                .expect("a mouse event");
            assert!(matches!(event, MouseEvent::Move { x: 12, y: 34 }), "{event:?}");
        })
        .await;
}

/// At a normal end (here the client's Disconnect Provider Ultimatum) the
/// server writes what is still queued within a time limit, so a client that
/// does not read cannot hold the connection open. The server drops the rest,
/// and the client reads much less than was queued.
// oracle: mutant the final flush waits for a client that does not read
#[tokio::test]
async fn the_final_flush_to_a_client_that_does_not_read_has_a_time_limit() {
    // The server's flush limit, and a margin for a server that starts its
    // flush later than the client starts to wait.
    const FLUSH_WAIT: Duration = ironrdp_server::FINAL_FLUSH_TIMEOUT.saturating_add(Duration::from_secs(3));
    const QUEUED: usize = 16 * 1024 * 1024;

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });
            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;
                let socket = tokio::net::TcpSocket::new_v4().expect("socket");
                socket.set_recv_buffer_size(4096).expect("SO_RCVBUF");
                let tcp_stream = socket.connect(server_addr).await.expect("TCP connect");
                let (mut framed, _) = connect_client_on(
                    tcp_stream,
                    |client_addr| {
                        connector::ClientConnector::new(default_client_config(), client_addr)
                            .with_static_channel(DrdynvcClient::new())
                    },
                    |stream| stream,
                )
                .await;

                ev.send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                    messages: vec![SvcMessage::from(vec![0u8; QUEUED])],
                }))
                .unwrap();
                wait_until_unread(framed.get_inner().0.get_ref().0, 2048).await;
                let disconnect = X224(pdu::mcs::DisconnectProviderUltimatum::from_reason(
                    pdu::mcs::DisconnectReason::UserRequested,
                ));
                framed
                    .write_all(&encode_vec(&disconnect).expect("encode disconnect"))
                    .await
                    .expect("write disconnect");

                // Wait briefly after disconnecting so a server without a final flush would already have dropped its
                // queued output, then verify queued bytes still arrive before the flush deadline expires.
                tokio::time::sleep(Duration::from_millis(500)).await;
                let mut flushed = 0;
                tokio::time::timeout(Duration::from_secs(3), async {
                    while flushed < 2 * 1024 * 1024 {
                        let (_, frame) = framed
                            .read_pdu()
                            .await
                            .expect("queued output continues flushing before FINAL_FLUSH_TIMEOUT");
                        flushed += frame.len();
                    }
                })
                .await
                .expect("read flushed bytes before FINAL_FLUSH_TIMEOUT");

                // Stop reading until the server's flush limit expires, then verify the server closed the connection
                // instead of waiting for the rest of `QUEUED`.
                tokio::time::sleep(FLUSH_WAIT).await;
                let mut read = flushed;
                let end = tokio::time::timeout(Duration::from_secs(10), async {
                    while let Ok((_, frame)) = framed.read_pdu().await {
                        read += frame.len();
                    }
                })
                .await;
                ev.send(ServerEvent::Quit("bye".into())).unwrap();
                (end.is_ok(), flushed, read)
            });
            let (ended, flushed, read) = client.await.expect("client");
            server_task.abort();
            assert!(
                2 * 1024 * 1024 <= flushed,
                "only {flushed} bytes flushed after disconnect"
            );
            assert!(ended, "the server closed the connection");
            assert!(
                read < QUEUED / 2,
                "the client read {read} of {QUEUED} queued bytes: the server waited for it"
            );
        })
        .await;
}

/// Server clipboard with no clipboard behind it: the channel only answers
/// the client's PDUs.
#[derive(Debug)]
struct NoClipboard;

impl_as_any!(NoClipboard);

impl ironrdp::cliprdr::backend::CliprdrBackend for NoClipboard {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }
    fn client_capabilities(&self) -> ironrdp::cliprdr::pdu::ClipboardGeneralCapabilityFlags {
        ironrdp::cliprdr::pdu::ClipboardGeneralCapabilityFlags::empty()
    }
    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ironrdp::cliprdr::pdu::ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, _: &[ironrdp::cliprdr::pdu::ClipboardFormat]) {}
    fn on_format_data_request(&mut self, _: ironrdp::cliprdr::pdu::FormatDataRequest) {}
    fn on_format_data_response(&mut self, _: ironrdp::cliprdr::pdu::FormatDataResponse<'_>) {}
    fn on_file_contents_request(&mut self, _: ironrdp::cliprdr::pdu::FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: ironrdp::cliprdr::pdu::FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: ironrdp::cliprdr::pdu::LockDataId) {}
    fn on_unlock(&mut self, _: ironrdp::cliprdr::pdu::LockDataId) {}
}

struct NoClipboardFactory;

impl ironrdp::cliprdr::backend::CliprdrBackendFactory for NoClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn ironrdp::cliprdr::backend::CliprdrBackend> {
        Box::new(NoClipboard)
    }
}

impl ServerEventSender for NoClipboardFactory {
    fn set_sender(&mut self, _: UnboundedSender<ServerEvent>) {}
}

impl server::CliprdrServerFactory for NoClipboardFactory {}

/// Client side of the CLIPRDR static channel that ignores what it gets.
#[derive(Debug)]
struct RawCliprdrClient;

impl_as_any!(RawCliprdrClient);

impl SvcProcessor for RawCliprdrClient {
    fn channel_name(&self) -> gcc::ChannelName {
        gcc::ChannelName::from_static(b"cliprdr\0")
    }

    fn process(&mut self, _: &[u8]) -> pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

impl ironrdp::svc::SvcClientProcessor for RawCliprdrClient {}

/// A client that sends requests and does not read the replies: the server
/// stops reading from it once the queued replies reach their bound, so its
/// memory does not grow without limit. Each Format List gets a Format List
/// Response, as MS-RDPECLIP 3.1.5.2.2, ["Processing a Format List PDU"],
/// requires. The Format Lists here are empty, so each response is about as
/// large as its request.
///
/// ["Processing a Format List PDU"]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeclip/4e414864-6880-4b0d-8af7-1838ca000c2d
// oracle: mutant the server reads requests without a bound on the replies it queues
#[tokio::test]
async fn a_client_that_does_not_read_its_replies_is_not_read_further() {
    struct MouseRecorder(UnboundedSender<MouseEvent>);

    impl RdpServerInputHandler for MouseRecorder {
        fn keyboard(&mut self, _: KeyboardEvent) {}
        fn mouse(&mut self, event: MouseEvent) {
            let _ = self.0.send(event);
        }
    }

    // Replies the server may queue (`MAX_QUEUED_REPLY_BYTES`), plus what the
    // socket buffers on both sides hold, is far below this.
    const FLOOD_BYTES: usize = 64 * 1024 * 1024;

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let (mouse_tx, mut mouse_rx) = mpsc::unbounded_channel();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(MouseRecorder(mouse_tx))
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_cliprdr_factory(Some(Box::new(NoClipboardFactory)))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });
            let client = tokio::task::spawn_local(async move {
                let server_addr = local_addr_of(&ev).await;
                let socket = tokio::net::TcpSocket::new_v4().expect("socket");
                socket.set_recv_buffer_size(4096).expect("SO_RCVBUF");
                socket.set_send_buffer_size(4096).expect("SO_SNDBUF");
                let tcp_stream = socket.connect(server_addr).await.expect("TCP connect");
                let (framed, result) = connect_client_on(
                    tcp_stream,
                    |client_addr| {
                        connector::ClientConnector::new(default_client_config(), client_addr)
                            .with_static_channel(RawCliprdrClient)
                    },
                    |stream| stream,
                )
                .await;
                let (mut reader, mut writer) = ironrdp_tokio::split_tokio_framed(framed);
                let channel_id = result
                    .static_channels
                    .get_channel_id_by_type::<RawCliprdrClient>()
                    .expect("the CLIPRDR channel joined");

                let format_list = ironrdp::cliprdr::pdu::ClipboardPdu::FormatList(
                    ironrdp::cliprdr::pdu::FormatList::new_unicode(&[], false).expect("format list"),
                );
                let message = SvcMessage::from(format_list).with_flags(ironrdp::svc::ChannelFlags::SHOW_PROTOCOL);
                let one = ironrdp::svc::client_encode_svc_messages(vec![message], channel_id, result.user_channel_id)
                    .expect("encode format list");
                let batch = one.repeat(1000);

                let input = pdu::input::fast_path::FastPathInput::new(vec![
                    pdu::input::fast_path::FastPathInputEvent::MouseEvent(pdu::input::MousePdu {
                        flags: pdu::input::mouse::PointerFlags::MOVE,
                        number_of_wheel_rotation_units: 0,
                        x_position: 45,
                        y_position: 67,
                    }),
                ])
                .expect("mouse input");
                let input_bytes = encode_vec(&input).expect("encode mouse input");

                // The flood ends when the server reads nothing for 4 s, much longer than a slow moment of a busy host.
                // Keep the write future alive so framing is not truncated mid-PDU before draining replies.
                let sent = Arc::new(AtomicUsize::new(0));
                let stop_flood = Arc::new(AtomicBool::new(false));
                let mut send_task = core::pin::pin!(async {
                    while !stop_flood.load(Ordering::Acquire) && sent.load(Ordering::Acquire) < FLOOD_BYTES {
                        writer.write_all(&batch).await.expect("write format lists");
                        sent.fetch_add(batch.len(), Ordering::Release);
                    }
                    writer.write_all(&input_bytes).await.expect("write mouse input");
                });
                loop {
                    let before = sent.load(Ordering::Acquire);
                    let stalled = tokio::select! {
                        () = &mut send_task => panic!("flood finished all {FLOOD_BYTES} bytes without pausing"),
                        () = tokio::time::sleep(Duration::from_secs(4)) => sent.load(Ordering::Acquire) == before,
                    };
                    if stalled {
                        break;
                    }
                }
                let paused_at = sent.load(Ordering::Acquire);
                stop_flood.store(true, Ordering::Release);

                // Drain queued replies so `queued_reply_bytes` falls back within `MAX_QUEUED_REPLY_BYTES`, and verify
                // the server resumes reading client PDUs.
                let ((), resumed_event) = tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(&mut send_task, async {
                        loop {
                            tokio::select! {
                                pdu = reader.read_pdu() => {
                                    pdu.expect("read queued reply");
                                }
                                event = mouse_rx.recv() => break event.expect("mouse channel open"),
                            }
                        }
                    })
                })
                .await
                .expect("client reads resumed once queued replies drained");

                ev.send(ServerEvent::Quit("bye".into())).unwrap();
                (paused_at, resumed_event)
            });
            let (sent, resumed_event) = client.await.expect("client");
            server_task.abort();
            // The flood went past the reply bound, so the server stopped
            // reading because of it, not because the flood ended early.
            assert!(
                ironrdp_server::MAX_QUEUED_REPLY_BYTES < sent,
                "the flood stopped after {sent} bytes, before the reply bound"
            );
            assert!(
                sent < 16 * 1024 * 1024,
                "the server read {sent} bytes of requests from a client that reads no replies"
            );
            assert!(
                matches!(resumed_event, MouseEvent::Move { x: 45, y: 67 }),
                "{resumed_event:?}"
            );
        })
        .await;
}

/// Counts how often each `ConnectionHandler` hook reached the handler.
/// `on_accept` fires before a connection is served, `on_connection_info`
/// mid-connection, `on_disconnected` after it ends.
#[derive(Default)]
struct HookCounts {
    accept: AtomicUsize,
    info: AtomicUsize,
    disconnected: AtomicUsize,
    /// The peer of each `on_accept`, the `ConnectionInfo::peer_addr` of each
    /// `on_connection_info`, and the peer of each `on_disconnected`, in call order.
    accept_peers: StdMutex<Vec<SocketAddr>>,
    info_peers: StdMutex<Vec<Option<SocketAddr>>>,
    disconnected_peers: StdMutex<Vec<SocketAddr>>,
}

impl HookCounts {
    fn get(&self) -> (usize, usize, usize) {
        (
            self.accept.load(Ordering::SeqCst),
            self.info.load(Ordering::SeqCst),
            self.disconnected.load(Ordering::SeqCst),
        )
    }

    /// Poll until `done` holds for the counts, or a generous deadline passes.
    async fn wait_until(&self, done: impl Fn((usize, usize, usize)) -> bool) -> (usize, usize, usize) {
        poll_until(|| done(self.get())).await;
        self.get()
    }
}

/// Poll `done` every 20 ms until it holds or a generous 5 s deadline passes;
/// returns whether it held.
async fn poll_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        if deadline <= Instant::now() {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

struct HookRecorder(Arc<HookCounts>);

impl server::ConnectionHandler for HookRecorder {
    fn on_accept(&mut self, peer: SocketAddr) -> bool {
        self.0.accept_peers.lock().unwrap().push(peer);
        self.0.accept.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn on_connection_info(&mut self, info: &server::ConnectionInfo) {
        self.0.info_peers.lock().unwrap().push(info.peer_addr);
        self.0.info.fetch_add(1, Ordering::SeqCst);
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        _duration: Duration,
        _error: Option<&server::ServerError>,
    ) -> server::PostConnectionAction {
        self.0.disconnected_peers.lock().unwrap().push(peer);
        self.0.disconnected.fetch_add(1, Ordering::SeqCst);
        server::PostConnectionAction::Continue
    }
}

/// A TLS server under `policy` whose connection handler records into the
/// returned counts. Keep the returned display sender alive for the test: once
/// it drops, the display stream ends and the server closes the session.
fn hook_recording_server(
    policy: server::ConnectionPolicy,
) -> (RdpServer, Arc<HookCounts>, UnboundedSender<DisplayUpdate>) {
    let counts = Arc::new(HookCounts::default());
    let (server, display_tx) = handler_server(Box::new(HookRecorder(Arc::clone(&counts))), policy);
    (server, counts, display_tx)
}

/// A TLS server under `policy` with `handler` as its connection handler. Keep
/// the returned display sender alive for the test: once it drops, the display
/// stream ends and the server closes the session.
fn handler_server(
    handler: Box<dyn server::ConnectionHandler>,
    policy: server::ConnectionPolicy,
) -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    handler_server_with_desktop_limit(handler, policy, None)
}

fn handler_server_with_desktop_limit(
    handler: Box<dyn server::ConnectionHandler>,
    policy: server::ConnectionPolicy,
    desktop_limit: Option<DesktopSize>,
) -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_connection_handler(Some(handler))
        .with_connection_policy(policy)
        .with_honor_client_desktop_size(desktop_limit)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    (server, display_tx)
}

async fn local_addr_of(ev: &UnboundedSender<ServerEvent>) -> SocketAddr {
    let (tx, rx) = oneshot::channel();
    ev.send(ServerEvent::GetLocalAddr(tx)).unwrap();
    rx.await.unwrap().unwrap()
}

/// Serve one real client through the full handshake under `policy` and report
/// `(on_accept reached the handler, on_connection_info reached the handler)`.
async fn hooks_reaching_handler_under(policy: server::ConnectionPolicy) -> (bool, bool) {
    let (mut server, counts, _display_tx) = hook_recording_server(policy);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let (client, _) = connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(default_client_config(), client_addr)
            })
            .await;

            // The client is now active, so the server has finished its side of
            // the handshake. Keep the connection open while the hook lands.
            let (accept, info, _) = counts.wait_until(|(_, info, _)| info >= 1).await;

            drop(client);
            server_task.abort();
            (accept >= 1, info >= 1)
        })
        .await
}

/// `(desktop, device)` scale factors as `ConnectionInfo` reports them.
type ScaleFactors = (Option<u32>, Option<u32>);

/// Records the `ConnectionInfo` that `on_connection_info` reports.
struct ConnectionInfoRecorder(Arc<StdMutex<Option<server::ConnectionInfo>>>);

impl server::ConnectionHandler for ConnectionInfoRecorder {
    fn on_connection_info(&mut self, info: &server::ConnectionInfo) {
        *self.0.lock().unwrap() = Some(info.clone());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientSessionConfig {
    flags: ClientInfoFlags,
    performance_flags: PerformanceFlags,
    keyboard_layout: u32,
    keyboard_type: gcc::KeyboardType,
    keyboard_subtype: u32,
    keyboard_functional_keys_count: u32,
    ime_file_name: String,
    desktop_size: Option<(u16, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionSetupEvent {
    ClientInfo(ClientInfoFlags),
    ClientSessionConfig(ClientSessionConfig),
    ConnectionInfo(ClientSessionConfig),
}

struct SessionConfigRecorder(Arc<StdMutex<Vec<SessionSetupEvent>>>);

impl server::ConnectionHandler for SessionConfigRecorder {
    fn on_client_info(&mut self, flags: ClientInfoFlags) -> ServerResult<()> {
        self.0.lock().unwrap().push(SessionSetupEvent::ClientInfo(flags));
        Ok(())
    }

    fn on_client_session_config(
        &mut self,
        flags: ClientInfoFlags,
        performance_flags: PerformanceFlags,
        keyboard_layout: u32,
        keyboard_type: gcc::KeyboardType,
        keyboard_subtype: u32,
        keyboard_functional_keys_count: u32,
        ime_file_name: &str,
        desktop_size: DesktopSize,
    ) -> ServerResult<()> {
        self.0
            .lock()
            .unwrap()
            .push(SessionSetupEvent::ClientSessionConfig(ClientSessionConfig {
                flags,
                performance_flags,
                keyboard_layout,
                keyboard_type,
                keyboard_subtype,
                keyboard_functional_keys_count,
                ime_file_name: ime_file_name.to_owned(),
                desktop_size: Some((desktop_size.width, desktop_size.height)),
            }));
        Ok(())
    }

    fn on_connection_info(&mut self, info: &server::ConnectionInfo) {
        self.0
            .lock()
            .unwrap()
            .push(SessionSetupEvent::ConnectionInfo(ClientSessionConfig {
                flags: info.client_info_flags,
                performance_flags: info.performance_flags,
                keyboard_layout: info.keyboard_layout,
                keyboard_type: info.keyboard_type,
                keyboard_subtype: info.keyboard_subtype,
                keyboard_functional_keys_count: info.keyboard_functional_keys_count,
                ime_file_name: info.ime_file_name.clone(),
                desktop_size: None,
            }));
    }
}

/// A real client sends settings before capability exchange, and the server reports them through setup callbacks.
async fn client_session_config_reported(desktop_limit: Option<DesktopSize>) -> Vec<SessionSetupEvent> {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let (mut server, _display_tx) = handler_server_with_desktop_limit(
        Box::new(SessionConfigRecorder(Arc::clone(&seen))),
        server::ConnectionPolicy::Queue,
        desktop_limit,
    );
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let (client, _) = connect_client(server_addr, |client_addr| {
                let mut config = default_client_config();
                config.desktop_size = DesktopSize {
                    width: 1280,
                    height: 720,
                };
                config.audio_playback_mode = Some(connector::AudioPlaybackMode::Disabled);
                config.keyboard_layout = 0x0409;
                config.keyboard_type = gcc::KeyboardType::JAPANESE;
                config.keyboard_subtype = 0x1234_5678;
                config.keyboard_functional_keys_count = 13;
                config.ime_file_name = "test-ime.dll".to_owned();
                config.performance_flags = PerformanceFlags::DISABLE_WALLPAPER | PerformanceFlags::DISABLE_THEMING;
                connector::ClientConnector::new(config, client_addr)
            })
            .await;

            assert!(
                poll_until(|| seen.lock().unwrap().len() == 3).await,
                "client session callbacks did not complete"
            );
            drop(client);
            server_task.abort();
            seen.lock().unwrap().clone()
        })
        .await
}

#[tokio::test]
async fn server_forwards_client_session_configuration_before_connection_info() {
    let events = Box::pin(client_session_config_reported(None)).await;
    // oracle: mutant omitted or reordered setup callbacks before connection info
    assert_eq!(events.len(), 3);

    let SessionSetupEvent::ClientInfo(flags) = &events[0] else {
        panic!("Client Info callback must run first");
    };
    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1 (Info Packet flags)
    assert!(flags.contains(ClientInfoFlags::NO_AUDIO_PLAYBACK));

    // oracle: spec MS-RDPBCGR §§ 2.2.1.3.2 and 2.2.1.11.1.1.1 (Client Core Data and Extended Info Packet fields)
    let expected = ClientSessionConfig {
        flags: *flags,
        performance_flags: PerformanceFlags::DISABLE_WALLPAPER | PerformanceFlags::DISABLE_THEMING,
        keyboard_layout: 0x0409,
        keyboard_type: gcc::KeyboardType::JAPANESE,
        keyboard_subtype: 0x1234_5678,
        keyboard_functional_keys_count: 13,
        ime_file_name: "test-ime.dll".to_owned(),
        desktop_size: Some((DESKTOP_WIDTH, DESKTOP_HEIGHT)),
    };
    assert_eq!(events[1], SessionSetupEvent::ClientSessionConfig(expected.clone()));

    let expected_connection_info = ClientSessionConfig {
        desktop_size: None,
        ..expected
    };
    assert_eq!(events[2], SessionSetupEvent::ConnectionInfo(expected_connection_info));
}

// oracle: mutant forwarding the display size instead of the adopted or clamped GCC desktop request
#[rstest::rstest]
#[case::adopted(1920, 1080, 1280, 720)]
#[case::clamped(1100, 600, 1100, 600)]
#[tokio::test]
async fn client_session_config_reports_honored_desktop_size(
    #[case] max_width: u16,
    #[case] max_height: u16,
    #[case] expected_width: u16,
    #[case] expected_height: u16,
) {
    let events = Box::pin(client_session_config_reported(Some(DesktopSize {
        width: max_width,
        height: max_height,
    })))
    .await;
    let SessionSetupEvent::ClientSessionConfig(config) = &events[1] else {
        panic!("missing session configuration callback");
    };
    assert_eq!(config.desktop_size, Some((expected_width, expected_height)));
}

fn assert_handler_cause(error: connector::ConnectorError) {
    assert!(
        error
            .source()
            .is_some_and(|source| source.to_string().contains("rejected"))
    );
}

// oracle: mutant early Client Info callback errors must not be discarded
#[tokio::test]
async fn client_info_handler_errors_reach_connection_setup() {
    let mut server = server_for_handle_tests(Some(Box::new(RejectClientInfo(Arc::new(AtomicBool::new(false))))));
    let error = ironrdp::acceptor::ConnectionSetupHandler::handle_client_info(&mut server, ClientInfoFlags::empty())
        .await
        .unwrap_err();
    assert_handler_cause(error);
}

// oracle: mutant session configuration callback errors must not be discarded
#[tokio::test]
async fn client_session_config_handler_errors_reach_connection_setup() {
    let mut server = server_for_handle_tests(Some(Box::new(RejectClientSessionConfig(Arc::new(AtomicBool::new(
        false,
    ))))));
    let error = ironrdp::acceptor::ConnectionSetupHandler::handle_client_session_config(
        &mut server,
        ClientInfoFlags::empty(),
        PerformanceFlags::empty(),
        0,
        gcc::KeyboardType::IBM_ENHANCED,
        0,
        0,
        "",
        DesktopSize {
            width: DESKTOP_WIDTH,
            height: DESKTOP_HEIGHT,
        },
    )
    .await
    .unwrap_err();
    assert_handler_cause(error);
}

struct RejectClientInfo(Arc<AtomicBool>);

impl server::ConnectionHandler for RejectClientInfo {
    fn on_client_info(&mut self, _flags: ClientInfoFlags) -> ServerResult<()> {
        self.0.store(true, Ordering::SeqCst);
        Err(server::ServerError::reason("test client info", "rejected"))
    }
}

struct RejectClientSessionConfig(Arc<AtomicBool>);

impl server::ConnectionHandler for RejectClientSessionConfig {
    fn on_client_session_config(
        &mut self,
        _flags: ClientInfoFlags,
        _performance_flags: PerformanceFlags,
        _keyboard_layout: u32,
        _keyboard_type: gcc::KeyboardType,
        _keyboard_subtype: u32,
        _keyboard_functional_keys_count: u32,
        _ime_file_name: &str,
        _desktop_size: DesktopSize,
    ) -> ServerResult<()> {
        self.0.store(true, Ordering::SeqCst);
        Err(server::ServerError::reason("test session config", "rejected"))
    }
}

async fn connection_fails_for_handler(handler: Box<dyn server::ConnectionHandler>) -> bool {
    let (mut server, _display_tx) = handler_server(handler, server::ConnectionPolicy::Queue);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });
            let server_addr = local_addr_of(&ev).await;
            let result = connect_client_with(
                server_addr,
                |client_addr| connector::ClientConnector::new(default_client_config(), client_addr),
                |stream| stream,
            )
            .await;
            server_task.abort();
            result.is_err()
        })
        .await
}

// oracle: mutant discarded Client Info callback rejection lets connection setup succeed
#[tokio::test]
async fn client_info_callback_rejection_stops_real_connection_setup() {
    let callback_called = Arc::new(AtomicBool::new(false));
    let connection_failed = Box::pin(connection_fails_for_handler(Box::new(RejectClientInfo(Arc::clone(
        &callback_called,
    )))))
    .await;

    assert!(
        callback_called.load(Ordering::SeqCst),
        "server did not invoke the rejecting callback"
    );
    assert!(
        connection_failed,
        "client connection succeeded despite callback rejection"
    );
}

// oracle: mutant discarded session configuration callback rejection lets connection setup succeed
#[tokio::test]
async fn client_session_config_callback_rejection_stops_real_connection_setup() {
    let callback_called = Arc::new(AtomicBool::new(false));
    let connection_failed = Box::pin(connection_fails_for_handler(Box::new(RejectClientSessionConfig(
        Arc::clone(&callback_called),
    ))))
    .await;

    assert!(
        callback_called.load(Ordering::SeqCst),
        "server did not invoke the rejecting callback"
    );
    assert!(
        connection_failed,
        "client connection succeeded despite callback rejection"
    );
}

/// Connect a real client announcing `desktop_scale_factor` (and
/// `device_scale_factor`, when given) and report the `(desktop, device)` scale
/// factors `on_connection_info` received.
async fn scale_factors_reported_for(desktop_scale_factor: u32, device_scale_factor: Option<u32>) -> ScaleFactors {
    let info = Box::pin(connection_info_reported_for(move |config| {
        config.desktop_scale_factor = desktop_scale_factor;
        config.device_scale_factor = device_scale_factor;
    }))
    .await;
    (info.desktop_scale_factor, info.device_scale_factor)
}

/// Connect a real client whose configuration `configure` adjusts and report the `ConnectionInfo` that
/// `on_connection_info` received.
async fn connection_info_reported_for(
    configure: impl FnOnce(&mut connector::Config) + 'static,
) -> server::ConnectionInfo {
    let seen = Arc::new(StdMutex::new(None));
    let (mut server, _display_tx) = handler_server(
        Box::new(ConnectionInfoRecorder(Arc::clone(&seen))),
        server::ConnectionPolicy::Queue,
    );
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let (client, _) = connect_client(server_addr, |client_addr| {
                let mut config = default_client_config();
                configure(&mut config);
                connector::ClientConnector::new(config, client_addr)
            })
            .await;

            assert!(
                poll_until(|| seen.lock().unwrap().is_some()).await,
                "on_connection_info never fired"
            );
            drop(client);
            server_task.abort();
            seen.lock().unwrap().take().expect("checked above")
        })
        .await
}

/// The client's name, RDP version and build from its GCC Client Core Data, MS-RDPBCGR [2.2.1.3.2], and the General
/// Capability Set from its Confirm Active PDU, [2.2.7.1.1], reach `ConnectionInfo`.
///
/// [2.2.1.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/00f1da4a-ee9c-421a-852f-c19f92343d73
/// [2.2.7.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/41dc6845-07dc-4af6-bc14-d8281acd4877
// oracle: spec MS-RDPBCGR §2.2.1.3.2 (clientName, version, clientBuild) and §2.2.7.1.1 (osMajorType, osMinorType)
// oracle: mutant RdpServer leaving the client identity fields at their defaults, or reporting the server's own version
#[tokio::test]
async fn connection_info_reports_the_client_identity() {
    let info = Box::pin(connection_info_reported_for(|config| {
        config.client_name = "KIOSK-7".to_owned();
        config.client_build = 26100;
        config.rdp_version = gcc::RdpVersion::V10_9;
        config.platform = MajorPlatformType::OS2;
        config.minor_platform = MinorPlatformType::OS2V21;
    }))
    .await;

    assert_eq!(info.client_name, "KIOSK-7");
    assert_eq!(info.client_build, 26100);
    assert_eq!(info.client_version, gcc::RdpVersion::V10_9);
    let general = info
        .client_general_capabilities
        .expect("the client sends a General Capability Set");
    assert_eq!(general.major_platform_type, MajorPlatformType::OS2);
    assert_eq!(general.minor_platform_type, MinorPlatformType::OS2V21);
}

/// The client's `AlternateShell` and `WorkingDir`, MS-RDPBCGR [2.2.1.11.1.1], reach `ConnectionInfo` each in its own
/// field.
///
/// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1
// oracle: mutant RdpServer filling ConnectionInfo::alternate_shell from the working directory, or the reverse
#[tokio::test]
async fn connection_info_reports_the_client_alternate_shell_and_work_dir() {
    let info = Box::pin(connection_info_reported_for(|config| {
        config.alternate_shell = "curtain".to_owned();
        config.work_dir = "/Users/shared".to_owned();
    }))
    .await;

    assert_eq!(info.alternate_shell, "curtain");
    assert_eq!(info.work_dir, "/Users/shared");
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (desktopWidth, desktopHeight) and §2.2.7.1.2 (preferredBitsPerPixel)
// oracle: mutant RdpServer reporting its own desktop size or Bitmap Capability Set as the client's
#[tokio::test]
async fn connection_info_reports_the_desktop_size_the_client_asked_for() {
    // Never the size the server serves.
    let asked = (DESKTOP_WIDTH + 576, DESKTOP_HEIGHT + 132);
    let info = Box::pin(connection_info_reported_for(move |config| {
        config.desktop_size.width = asked.0;
        config.desktop_size.height = asked.1;
        // The server's own Bitmap Capability Set says 32.
        config.bitmap = Some(connector::BitmapConfig {
            lossy_compression: false,
            color_depth: 16,
            codecs: pdu::rdp::capability_sets::client_codecs_capabilities(&[]).expect("codecs"),
            drawing_orders: false,
        });
    }))
    .await;

    assert_eq!((info.client_desktop_size.width, info.client_desktop_size.height), asked);
    let bitmap = info
        .client_bitmap_capabilities
        .expect("the client sends a Bitmap Capability Set");
    assert_eq!(bitmap.pref_bits_per_pix, 16);
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (a desktopScaleFactor in 100..=500 with a deviceScaleFactor of 100/140/180 is reported)
#[tokio::test]
async fn connection_info_reports_the_client_scale_factors() {
    // A 2x client on a 140% device: both values are chosen here, so neither
    // depends on the connector's defaults.
    assert_eq!(
        Box::pin(scale_factors_reported_for(200, Some(140))).await,
        (Some(200), Some(140))
    );
}

// oracle: reference crates/ironrdp-server/src/server.rs ConnectionInfo::new docs (fields the constructor leaves unset can be set on the result)
#[test]
fn connection_info_scale_factors_can_be_set_downstream() {
    // An executable example of the documented pattern: ConnectionInfo is
    // non_exhaustive, so a downstream ConnectionHandler test builds the
    // 2x-client case from new() and sets the fields it needs.
    let mut info = server::ConnectionInfo::new(0, gcc::KeyboardType::IBM_ENHANCED, String::new());
    assert_eq!((info.desktop_scale_factor, info.device_scale_factor), (None, None));
    info.desktop_scale_factor = Some(200);
    info.device_scale_factor = Some(100);
}

// oracle: mutant new ConnectionInfo fields retain neutral defaults
#[test]
fn connection_info_new_defaults_client_session_fields() {
    let info = server::ConnectionInfo::new(0, gcc::KeyboardType::IBM_ENHANCED, String::new());
    assert!(info.client_name.is_empty());
    assert_eq!(info.client_version, gcc::RdpVersion(0));
    assert_eq!(info.client_build, 0);
    assert!(info.client_general_capabilities.is_none());
    assert!(info.client_bitmap_capabilities.is_none());
    assert_eq!(
        (info.client_desktop_size.width, info.client_desktop_size.height),
        (0, 0)
    );
    assert_eq!(info.keyboard_subtype, 0);
    assert_eq!(info.keyboard_functional_keys_count, 0);
    assert_eq!(info.performance_flags, PerformanceFlags::empty());
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (values outside 100..=500 / 100|140|180 MUST be ignored)
#[tokio::test]
async fn connection_info_ignores_out_of_range_scale_factors() {
    // A desktop scale of 0 is out of range. The connector then sends a device
    // scale of 0 too (it pairs an invalid desktop scale with Some(0)), so the
    // wire carries (0, 0); a connector change there would alter this input.
    // Both are outside the specified ranges, so both must read as unset.
    assert_eq!(Box::pin(scale_factors_reported_for(0, None)).await, (None, None));
}

// A client must not send PTRFLAGS_HWHEEL to a server that does not set TS_INPUT_FLAG_MOUSE_HWHEEL.
// oracle: spec MS-RDPBCGR §2.2.8.1.1.3.1.1.3
// oracle: regression #2235
#[tokio::test]
async fn server_advertises_horizontal_mouse_wheel_input() {
    let (mut server, _counts, _display_tx) = hook_recording_server(server::ConnectionPolicy::Queue);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    let input_flags = local
        .run_until(async move {
            let server_task = tokio::task::spawn_local(async move {
                let _ = server.run().await;
            });

            let server_addr = local_addr_of(&ev).await;
            let (client, connection_result) = connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(default_client_config(), client_addr)
            })
            .await;

            drop(client);
            server_task.abort();
            connection_result.input_flags
        })
        .await;

    assert!(input_flags.contains(InputFlags::TS_MOUSE_HWHEEL), "{input_flags:?}");
}

#[tokio::test]
async fn connection_handler_hooks_reach_handler_under_queue() {
    let (accept, info) = Box::pin(hooks_reaching_handler_under(server::ConnectionPolicy::Queue)).await;
    assert!(accept && info, "Queue: on_accept={accept}, on_connection_info={info}");
}

#[tokio::test]
async fn connection_handler_hooks_reach_handler_under_preempt() {
    let (accept, info) = Box::pin(hooks_reaching_handler_under(server::ConnectionPolicy::Preempt)).await;
    assert!(accept && info, "Preempt: on_accept={accept}, on_connection_info={info}");
}

#[tokio::test]
async fn connection_handler_hooks_reach_handler_under_reject() {
    let (accept, info) = Box::pin(hooks_reaching_handler_under(server::ConnectionPolicy::Reject)).await;
    assert!(accept && info, "Reject: on_accept={accept}, on_connection_info={info}");
}

/// The interleaving the shared handler exists for: under `Preempt`, a second
/// client's `on_accept` runs through the race's handle while the first session
/// is live, the newcomer takes over, the evicted session's `on_disconnected`
/// still lands, and the newcomer's own `on_connection_info` reaches the same
/// handler.
#[tokio::test]
async fn connection_handler_sees_every_hook_across_a_preemption() {
    let (mut server, counts, _display_tx) = hook_recording_server(server::ConnectionPolicy::Preempt);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;
        let connect = || {
            connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(default_client_config(), client_addr)
            })
        };

        let (mut first, _) = connect().await;
        assert_eq!(
            counts.wait_until(|(_, info, _)| info >= 1).await,
            (1, 1, 0),
            "first session: (on_accept, on_connection_info, on_disconnected)"
        );

        // The newcomer only finishes its handshake if it takes the session over.
        let (second, _) = tokio::time::timeout(Duration::from_secs(10), connect())
            .await
            .expect("the newcomer must take the session over");

        assert_eq!(
            counts.wait_until(|(_, info, disc)| info >= 2 && disc >= 1).await,
            (2, 2, 1),
            "after the takeover: both accepted, both reported connection info, the evicted one disconnected"
        );
        // Each session's connection info names its own peer, also the newcomer's, whose `on_accept` ran while the
        // first session was live.
        // oracle: regression #2332
        let accepted: Vec<_> = counts.accept_peers.lock().unwrap().iter().copied().map(Some).collect();
        assert_eq!(*counts.info_peers.lock().unwrap(), accepted);
        assert_ne!(accepted[0], accepted[1]);
        // The evicted session's `on_disconnected` names the peer that the same session's hooks named.
        assert_eq!(
            counts.disconnected_peers.lock().unwrap().as_slice(),
            [accepted[0].unwrap()]
        );

        // And the evicted client's transport is closed, not left open.
        let evicted = tokio::time::timeout(Duration::from_secs(5), async {
            while first.read_pdu().await.is_ok() {}
        })
        .await;
        assert!(evicted.is_ok(), "the evicted client's connection must be closed");

        drop(second);
        server_task.abort();
    }))
    .await;
}

// oracle: regression #2332
/// Under `Preempt`, the server accepts newcomers while a client is still in its
/// connection sequence, so a newcomer's `on_accept` can come before that client's
/// `on_connection_info`. `ConnectionInfo::peer_addr` still names the client.
#[tokio::test]
async fn connection_info_names_its_own_peer_after_a_later_on_accept() {
    let (mut server, counts, _display_tx) = hook_recording_server(server::ConnectionPolicy::Preempt);
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;

        // The client stops after the TLS upgrade.
        let client = UpgradedClient::connect(server_addr, |client_addr| {
            connector::ClientConnector::new(default_client_config(), client_addr)
        })
        .await;
        let client_addr = client.client_addr;

        let newcomer = TcpStream::connect(server_addr).await.expect("TCP connect");
        let newcomer_addr = newcomer.local_addr().expect("local_addr");
        assert_eq!(
            counts.wait_until(|(accept, _, _)| 2 <= accept).await,
            (2, 0, 0),
            "the newcomer's on_accept ran before the client's on_connection_info"
        );

        let _client = client.finalize(|stream| stream).await;
        assert_eq!(
            counts.wait_until(|(_, info, _)| 1 <= info).await,
            (2, 1, 0),
            "the client's on_connection_info ran"
        );

        assert_eq!(*counts.accept_peers.lock().unwrap(), [client_addr, newcomer_addr]);
        assert_eq!(*counts.info_peers.lock().unwrap(), [Some(client_addr)]);

        drop(newcomer);
        server_task.abort();
    }))
    .await;
}

// oracle: mutant a peer address left by a dropped `serve_connection` reaching the next `run_connection`
/// `run_connection` gets a stream and no address, so its `ConnectionInfo` has no
/// peer, also when it runs after a `serve_connection` that was dropped mid-session.
#[tokio::test]
async fn connection_info_has_no_peer_for_run_connection_after_a_dropped_serve_connection() {
    let (mut server, counts, _display_tx) = hook_recording_server(server::ConnectionPolicy::Queue);
    let (mut source, server_addr) = listener_source(true).await;
    let (drop_tx, drop_rx) = oneshot::channel::<()>();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            use server::ConnectionSource as _;

            let Ok(Some(first)) = source.accept().await else {
                return;
            };
            tokio::select! {
                _ = server.serve_connection(server::NextConnection::Incoming(first), &mut source) => {}
                _ = drop_rx => {}
            }
            let Ok(Some(second)) = source.accept().await else {
                return;
            };
            let _ = Box::pin(server.run_connection(second.stream)).await;
        });
        let connect = || {
            connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(default_client_config(), client_addr)
            })
        };

        let (_first, _) = connect().await;
        assert_eq!(
            counts.wait_until(|(_, info, _)| 1 <= info).await.1,
            1,
            "the first client's on_connection_info ran"
        );
        drop_tx.send(()).expect("the server task waits for the signal");

        let (_second, _) = connect().await;
        assert_eq!(
            counts.wait_until(|(_, info, _)| 2 <= info).await.1,
            2,
            "the second client's on_connection_info ran"
        );

        let info_peers = counts.info_peers.lock().unwrap().clone();
        assert!(info_peers[0].is_some(), "serve_connection gave the first client's peer");
        assert_eq!(info_peers[1], None);

        server_task.abort();
    }))
    .await;
}

/// Under `Hybrid` the out-of-the-box policy is `Preempt`: with no
/// `with_connection_policy` call, a second client that completes CredSSP takes
/// the session over, and the first client's connection is closed.
#[tokio::test]
async fn the_default_under_hybrid_lets_an_authenticated_newcomer_take_over() {
    const HYBRID_USER: &str = "user";
    const HYBRID_PASSWORD: &str = "password";

    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity");
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    // Keep the display sender alive: once it drops, the server closes the session.
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(acceptor, identity.pub_key.clone())
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let ev = server.event_sender().clone();

    let client_config = || connector::Config {
        credentials: connector::Credentials::UsernamePassword {
            username: HYBRID_USER.into(),
            password: HYBRID_PASSWORD.into(),
        },
        ..default_client_config()
    };

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;
        let connect = || {
            connect_client(server_addr, |client_addr| {
                connector::ClientConnector::new(client_config(), client_addr)
            })
        };

        let (mut first, _) = connect().await;

        // The newcomer can only finish its handshake if the server serves it,
        // which under `Queue` it would not do while `first` is live.
        let (second, _) = tokio::time::timeout(Duration::from_secs(10), connect())
            .await
            .expect("the authenticated newcomer must be served (Preempt), not queued");

        // The incumbent is evicted: its transport ends rather than staying open.
        let evicted = tokio::time::timeout(Duration::from_secs(5), async {
            while first.read_pdu().await.is_ok() {}
        })
        .await;
        assert!(evicted.is_ok(), "the incumbent's connection must be closed");

        drop(second);
        server_task.abort();
    }))
    .await;
}

/// A [`server::ConnectionSource`] over a TCP listener, standing in for an
/// embedder's own accept loop. With `report_peer` false it gives no peer
/// address, as a Unix socket or an AF_VSOCK listener would.
pub(super) struct ListenerSource {
    listener: TcpListener,
    report_peer: bool,
    /// The tag given to the next connection; 1 for the first.
    next_tag: u64,
}

#[async_trait::async_trait]
impl server::ConnectionSource for ListenerSource {
    type Stream = TcpStream;

    async fn accept(&mut self) -> std::io::Result<Option<server::IncomingConnection<TcpStream>>> {
        let (stream, peer) = self.listener.accept().await?;
        let incoming =
            server::IncomingConnection::new(stream, server::TransportTls::Managed, self.report_peer.then_some(peer))
                .with_tag(self.next_tag);
        self.next_tag += 1;
        Ok(Some(incoming))
    }
}

pub(super) async fn listener_source(report_peer: bool) -> (ListenerSource, SocketAddr) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    (
        ListenerSource {
            listener,
            report_peer,
            next_tag: 1,
        },
        addr,
    )
}

/// Checks that a connection made now is closed without being served, which
/// reads as end of stream, and that the live session `incumbent` carries on.
async fn assert_refused_and_incumbent_alive(
    server_addr: SocketAddr,
    incumbent: &mut Framed<TokioStream<TlsStream<TcpStream>>>,
) {
    use tokio::io::AsyncReadExt as _;

    incumbent
        .read_pdu()
        .await
        .expect("the incumbent's logon notification, sent at activation");
    let mut stream = TcpStream::connect(server_addr).await.expect("TCP connect");
    let mut buf = [0u8; 16];
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await,
            Ok(Ok(0) | Err(_))
        ),
        "the second connection must be closed, not left waiting"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), incumbent.read_pdu())
            .await
            .is_err(),
        "the live session must carry on"
    );
}

/// The TLS identity the e2e servers present, from the certificate and key
/// under `tests/certs`.
fn test_tls_identity() -> TlsIdentityCtx {
    let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-cert.pem");
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs/server-key.pem");
    TlsIdentityCtx::init_from_paths(&cert_path, &key_path).expect("failed to init TLS identity")
}

const HYBRID_USER: &str = "user";
const HYBRID_PASSWORD: &str = "password";

/// A server that authenticates clients with CredSSP, whose default policy under
/// that security is `Preempt`, and the display sender to keep alive for the
/// test: once it drops, the display stream ends and the server closes the
/// session.
pub(super) fn hybrid_server() -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    hybrid_server_with(None)
}

/// A [`hybrid_server`] with `handler` as its connection handler.
fn hybrid_server_with(
    handler: Option<Box<dyn server::ConnectionHandler>>,
) -> (RdpServer, UnboundedSender<DisplayUpdate>) {
    let identity = test_tls_identity();
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");

    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_connection_handler(handler)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    (server, display_tx)
}

/// The client configuration that logs in to [`hybrid_server`].
pub(super) fn hybrid_client_config() -> connector::Config {
    connector::Config {
        credentials: connector::Credentials::UsernamePassword {
            username: HYBRID_USER.into(),
            password: HYBRID_PASSWORD.into(),
        },
        ..default_client_config()
    }
}

/// Connects a client to a [`hybrid_server`] and then a second one, which takes
/// the session over, and checks that the first client's connection is closed.
/// Returns the second client, which keeps the session for as long as the caller
/// holds it.
async fn connect_hybrid_takeover(server_addr: SocketAddr) -> Framed<TokioStream<TlsStream<TcpStream>>> {
    let connect = || {
        connect_client(server_addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
    };

    let (mut first, _) = connect().await;
    let (second, _) = tokio::time::timeout(Duration::from_secs(10), connect())
        .await
        .expect("the authenticated newcomer must be served (Preempt), not queued");

    let evicted = tokio::time::timeout(Duration::from_secs(5), async {
        while first.read_pdu().await.is_ok() {}
    })
    .await;
    assert!(evicted.is_ok(), "the incumbent's connection must be closed");

    second
}

/// The same takeover as `the_default_under_hybrid_lets_an_authenticated_newcomer_take_over`,
/// for connections an embedder accepts itself and that have no peer address:
/// `serve` runs the race, so the second client takes the session over once it
/// has completed CredSSP, and the first client's connection is closed.
#[tokio::test]
async fn serve_lets_an_authenticated_newcomer_take_over_connections_without_a_peer_address() {
    let (mut server, _display_tx) = hybrid_server();
    let (mut source, server_addr) = listener_source(false).await;

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.serve(&mut source).await;
        });

        let second = connect_hybrid_takeover(server_addr).await;

        drop(second);
        server_task.abort();
    }))
    .await;
}

/// The embedder owns the accept loop and calls `serve_connection` for each
/// session: the connection that replaced a session comes back in the outcome and
/// is served next, without negotiating again.
#[tokio::test]
async fn serve_connection_hands_the_replacement_to_the_embedders_loop() {
    let (mut server, _display_tx) = hybrid_server();
    let (mut source, server_addr) = listener_source(false).await;
    let (served_tx, mut served_rx) = mpsc::unbounded_channel();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            use server::ConnectionSource as _;

            let mut next: server::NextConnection<TcpStream> = match source.accept().await {
                Ok(Some(first)) => server::NextConnection::Incoming(first),
                _ => return,
            };
            loop {
                let server::SessionOutcome { result, successor, .. } = server.serve_connection(next, &mut source).await;
                let _ = served_tx.send((
                    result.is_ok(),
                    successor.as_ref().map(server::AuthenticatedConnection::tag),
                ));
                next = match successor {
                    Some(winner) => server::NextConnection::Authenticated(winner),
                    None => match source.accept().await {
                        Ok(Some(incoming)) => server::NextConnection::Incoming(incoming),
                        _ => return,
                    },
                };
            }
        });
        let second = connect_hybrid_takeover(server_addr).await;

        let (_, successor_tag) = tokio::time::timeout(Duration::from_secs(5), served_rx.recv())
            .await
            .expect("the first session must report its outcome")
            .expect("outcome channel");
        assert_eq!(
            successor_tag,
            Some(2),
            "the outcome of the evicted session carries the replacement, with the tag its source gave it"
        );

        drop(second);
        server_task.abort();
    }))
    .await;
}

/// Under `Reject`, `serve` closes a connection that arrives mid-session at
/// once and leaves the live session alone.
#[tokio::test]
async fn serve_rejects_a_second_connection_under_reject() {
    let (mut server, counts, _display_tx) = hook_recording_server(server::ConnectionPolicy::Reject);
    let (mut source, server_addr) = listener_source(true).await;

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.serve(&mut source).await;
        });
        let (mut first, _) = connect_client(server_addr, |client_addr| {
            connector::ClientConnector::new(default_client_config(), client_addr)
        })
        .await;

        assert_refused_and_incumbent_alive(server_addr, &mut first).await;
        assert_eq!(counts.get().0, 1, "only the first connection reached on_accept");

        drop(first);
        server_task.abort();
    }))
    .await;
}

/// Refuses the second connection it is asked about.
struct RefuseSecond(Arc<AtomicUsize>);

impl server::ConnectionHandler for RefuseSecond {
    fn on_accept(&mut self, _peer: SocketAddr) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst) == 0
    }
}

/// `on_accept` gates a newcomer before it can negotiate, so under `Preempt` a
/// connection the handler refuses never takes the session over. The peer
/// address comes from the source.
#[tokio::test]
async fn serve_gates_a_preempting_newcomer_with_on_accept() {
    let acceptor = test_tls_identity()
        .make_acceptor()
        .expect("failed to build TLS acceptor");

    let asked = Arc::new(AtomicUsize::new(0));
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_connection_handler(Some(Box::new(RefuseSecond(Arc::clone(&asked)))))
        .with_connection_policy(server::ConnectionPolicy::Preempt)
        .build();
    server.set_credentials(Some(server::Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    let (mut source, server_addr) = listener_source(true).await;

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.serve(&mut source).await;
        });
        let (mut first, _) = connect_client(server_addr, |client_addr| {
            connector::ClientConnector::new(default_client_config(), client_addr)
        })
        .await;

        assert_refused_and_incumbent_alive(server_addr, &mut first).await;
        assert_eq!(asked.load(Ordering::SeqCst), 2, "on_accept saw both connections");

        drop(first);
        server_task.abort();
    }))
    .await;
}

/// What a server learns from a connection about a client that follows a Server Redirection PDU.
#[derive(Debug, PartialEq, Eq)]
struct RedirectedConnection {
    routing_token: Option<String>,
    redirected_session_id: Option<u32>,
    password_cookie: Option<Vec<u8>>,
}

struct RedirectionRecorder(UnboundedSender<RedirectedConnection>);

impl server::ConnectionHandler for RedirectionRecorder {
    fn on_connection_info(&mut self, info: &server::ConnectionInfo) {
        let _ = self.0.send(RedirectedConnection {
            routing_token: info.routing_token.clone(),
            redirected_session_id: info.redirected_session_id,
            password_cookie: info.password_cookie.as_ref().map(|cookie| cookie.0.clone()),
        });
    }
}

// oracle: spec MS-RDPBCGR §1.3.1.4.2 (the server can close after a client shutdown request).
#[tokio::test]
async fn client_requested_shutdown_reports_a_graceful_disconnect() {
    let result = client_session_result(|input, _| input.request_graceful_close()).await;
    assert!(
        matches!(result, Ok(session::GracefulDisconnectReason::UserInitiated)),
        "client-requested shutdown was not reported as graceful: {result:?}"
    );
}

// oracle: spec MS-RDPBCGR §1.3.1.4.2 (the server can close after a client shutdown request).
#[tokio::test]
async fn queued_close_shutdown_reports_a_graceful_disconnect() {
    let result = client_session_result(|input, _| {
        input.try_send(ironrdp_client::rdp::RdpInputEvent::Close).unwrap();
    })
    .await;
    assert!(
        matches!(result, Ok(session::GracefulDisconnectReason::UserInitiated)),
        "queued close was not reported as graceful: {result:?}"
    );
}

// oracle: mutant treating an unsolicited transport EOF as a user-requested shutdown.
#[tokio::test]
async fn unsolicited_server_disconnect_without_shutdown_remains_an_error() {
    let result = client_session_result(|_, server| server.quit("unexpected disconnect").unwrap()).await;
    assert!(result.is_err(), "an unsolicited disconnect was reported as graceful");
}

// oracle: mutant treating an incomplete server PDU as an orderly EOF after a shutdown request.
#[tokio::test]
async fn truncated_server_frame_during_shutdown_remains_an_error() {
    use ironrdp::pdu::mcs::McsMessage;
    use ironrdp::pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
    use ironrdp::pdu::x224::X224;
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};
    use tokio::io::AsyncWriteExt as _;

    let acceptor = test_tls_identity().make_acceptor().unwrap();
    let (mut server, display_tx) = auto_reconnect_server(false);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let local = tokio::task::LocalSet::new();
    let result = Box::pin(local.run_until(async move {
        let _display_tx = display_tx;
        let (server_stream, proxy_stream) = tokio::io::duplex(1024 * 1024);
        let server_task = tokio::task::spawn_local(async move {
            let _ = server
                .run_connection_with(server_stream, server::TransportTls::AlreadyDone)
                .await;
        });
        let proxy_task = tokio::task::spawn_local(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut client = ironrdp_tokio::TokioFramed::new(stream);
            let mut server = ironrdp_tokio::TokioFramed::new(proxy_stream);
            let (_, request) = client.read_pdu().await.unwrap();
            server.write_all(&request).await.unwrap();
            let (_, response) = server.read_pdu().await.unwrap();
            client.write_all(&response).await.unwrap();

            let client = acceptor.accept(client.into_inner_no_leftover()).await.unwrap();
            let server = server.into_inner_no_leftover();
            let (client_read, mut client_write) = tokio::io::split(client);
            let (server_read, mut server_write) = tokio::io::split(server);
            let mut client = ironrdp_tokio::TokioFramed::new(client_read);
            let mut server = ironrdp_tokio::TokioFramed::new(server_read);
            loop {
                tokio::select! {
                    frame = client.read_pdu() => {
                        let (action, frame) = frame.unwrap();
                        let shutdown = action == pdu::Action::X224
                            && matches!(
                                decode::<X224<McsMessage<'_>>>(&frame),
                                Ok(X224(McsMessage::SendDataRequest(request)))
                                    if matches!(
                                        decode::<ShareControlHeader>(request.user_data.as_ref()),
                                        Ok(ShareControlHeader {
                                            share_control_pdu: ShareControlPdu::Data(header),
                                            ..
                                        }) if matches!(header.share_data_pdu, ShareDataPdu::ShutdownRequest)
                                    )
                            );
                        if shutdown {
                            client_write.write_all(&[3, 0, 0, 8, 2]).await.unwrap();
                            client_write.shutdown().await.unwrap();
                            break;
                        }
                        server_write.write_all(&frame).await.unwrap();
                    }
                    frame = server.read_pdu() => {
                        let (_, frame) = frame.unwrap();
                        client_write.write_all(&frame).await.unwrap();
                    }
                }
            }
        });
        let config = shutdown_test_client_config(address, USERNAME, PASSWORD, false);
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match output_rx.recv().await.expect("the client is running") {
                    RdpOutputEvent::Connected => input.request_graceful_close(),
                    RdpOutputEvent::Terminated(result) => break result,
                    RdpOutputEvent::ConnectionFailure(error) => panic!("the client failed to connect: {error:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the client terminates");
        client_task.await.unwrap();
        proxy_task.await.unwrap();
        server_task.await.unwrap();
        result
    }))
    .await;
    assert!(result.is_err(), "a truncated server frame was reported as graceful");
}

// oracle: spec MS-RDPBCGR §3.2.7.1 (automatic reconnection follows a network error, not a requested close).
#[tokio::test]
async fn client_requested_shutdown_does_not_auto_reconnect() {
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let result = with_auto_reconnect_server(false, async |address, _, _display_tx| {
        let config = shutdown_test_client_config(address, USERNAME, PASSWORD, false);
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx).with_auto_reconnect(1);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());

        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match output_rx.recv().await {
                    Some(RdpOutputEvent::Connected) => break,
                    Some(RdpOutputEvent::ConnectionFailure(error)) => {
                        return Err(format!("the client failed to connect: {error:?}"));
                    }
                    Some(RdpOutputEvent::Terminated(result)) => {
                        return Err(format!("the client disconnected early: {result:?}"));
                    }
                    None => return Err("the client stopped before connecting".to_owned()),
                    _ => {}
                }
            }
            while !input.auto_reconnect_cookie_available() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            input.request_graceful_close();
            loop {
                match output_rx.recv().await {
                    Some(RdpOutputEvent::AutoReconnecting { .. }) => {
                        return Err("client-requested shutdown triggered a reconnect".to_owned());
                    }
                    Some(RdpOutputEvent::Terminated(result)) => return Ok(result),
                    None => return Err("the client stopped without a termination event".to_owned()),
                    _ => {}
                }
            }
        })
        .await;
        input.request_close();
        client_task.await.unwrap();
        result
    })
    .await;
    let result = result
        .expect("the client receives a cookie and shuts down")
        .expect("client-requested shutdown must not reconnect");
    assert!(
        matches!(result, Ok(session::GracefulDisconnectReason::UserInitiated)),
        "client-requested shutdown was not reported as graceful: {result:?}"
    );
}

fn shutdown_test_client_config(
    address: SocketAddr,
    username: &str,
    password: &str,
    credssp: bool,
) -> ironrdp_client::config::Config {
    use ironrdp_client::config::{ConfigBuilder, Destination};

    ConfigBuilder::new()
        .with_destination(Destination::from_parts("127.0.0.1", address.port()))
        .with_username(username)
        .with_password(password)
        .with_credssp(credssp)
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
        .build()
        .expect("client configuration")
}

async fn client_session_result(
    request: impl FnOnce(&ironrdp_client::rdp::RdpInputSender, &server::RdpServerHandle),
) -> session::SessionResult<session::GracefulDisconnectReason> {
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let (mut server, display_tx) = hybrid_server();
    let handle = server.handle().clone();
    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let _display_tx = display_tx;
        let server_task = tokio::task::spawn_local(async move { server.run().await.unwrap() });
        let address = handle.local_addr().await.unwrap().unwrap();
        let config = shutdown_test_client_config(address, HYBRID_USER, HYBRID_PASSWORD, true);
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());

        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match output_rx.recv().await.expect("the client is running") {
                    RdpOutputEvent::Connected => {
                        request(&input, &handle);
                        break;
                    }
                    RdpOutputEvent::ConnectionFailure(error) => {
                        return Err(format!("the client failed to connect: {error:?}"));
                    }
                    RdpOutputEvent::Terminated(result) => {
                        return Err(format!("the client disconnected early: {result:?}"));
                    }
                    _ => {}
                }
            }
            loop {
                match output_rx.recv().await.expect("the client is running") {
                    RdpOutputEvent::Terminated(result) => return Ok(result),
                    RdpOutputEvent::ConnectionFailure(error) => {
                        return Err(format!("the client failed during shutdown: {error:?}"));
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the client shuts down");
        client_task.await.unwrap();
        handle.quit("shutdown test complete").unwrap();
        server_task.await.unwrap();
        result.expect("the client connects")
    }))
    .await
}

/// An `RdpClient` follows a Server Redirection PDU received during its session to the target, here the same
/// server since the PDU carries no port.
/// The new connection carries the load-balancing information as the X.224 routing token, the session ID in the
/// Client Cluster Data and the password cookie in the Client Info PDU (MS-RDPBCGR 2.2.13.1), and the client
/// reports the redirection rather than a disconnection.
#[tokio::test]
async fn rdp_client_follows_a_server_redirection_to_its_target() {
    use ironrdp::pdu::rdp::server_redirection::ServerRedirectionPdu;
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    // An unpaired UTF-16 surrogate makes the cookie opaque binary data rather than a password.
    const COOKIE: [u8; 6] = [0x00, 0xD8, 0x42, 0x00, 0x00, 0x00];

    let identity = test_tls_identity();
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let (connections_tx, mut connections_rx) = mpsc::unbounded_channel();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .with_connection_handler(Some(Box::new(RedirectionRecorder(connections_tx))))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let redirection_handle = server.server_redirection_handle();
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", server_addr.port()))
            .with_username(HYBRID_USER)
            .with_password(HYBRID_PASSWORD)
            .with_tls(false)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
            .build()
            .expect("client configuration");
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());

        let mut events = Vec::new();
        let mut authentication = None;
        let mut wait_for = async |wanted: fn(&RdpOutputEvent) -> bool| {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let event = output_rx.recv().await.expect("the client is running");
                    // oracle: regression authentication outcomes for TLS and NTLM, including server redirection.
                    match &event {
                        RdpOutputEvent::Authentication { certificate, kerberos } => {
                            authentication = Some((*certificate, *kerberos));
                        }
                        RdpOutputEvent::Connected => assert_eq!(authentication.take(), Some((true, false))),
                        _ => {}
                    }
                    if !matches!(event, RdpOutputEvent::Image { .. } | RdpOutputEvent::DesktopUpdate(_)) {
                        events.push(format!("{event:?}"));
                    }
                    assert!(
                        !matches!(
                            event,
                            RdpOutputEvent::Terminated(_) | RdpOutputEvent::ConnectionFailure(_)
                        ),
                        "the client stopped: {events:?}"
                    );
                    if wanted(&event) {
                        return event;
                    }
                }
            })
            .await
            .expect("the client event arrives")
        };

        wait_for(|event| matches!(event, RdpOutputEvent::Connected)).await;
        let first = connections_rx.recv().await.expect("the first connection");
        assert_eq!(
            first,
            RedirectedConnection {
                routing_token: None,
                redirected_session_id: None,
                password_cookie: None,
            }
        );

        redirection_handle
            .redirect(ServerRedirectionPdu {
                session_id: 7,
                target_net_address: Some("127.0.0.1".into()),
                load_balance_info: Some(b"Cookie: msts=16777343.15629.0000\r\n".to_vec()),
                password: Some(COOKIE.to_vec()),
                ..ServerRedirectionPdu::default()
            })
            .expect("the server is running");

        let redirected = wait_for(|event| matches!(event, RdpOutputEvent::ServerRedirected { .. })).await;
        let RdpOutputEvent::ServerRedirected { target } = redirected else {
            unreachable!()
        };
        assert_eq!(target, format!("127.0.0.1:{}", server_addr.port()));
        wait_for(|event| matches!(event, RdpOutputEvent::Connected)).await;

        let second = connections_rx.recv().await.expect("the redirected connection");
        assert_eq!(
            second,
            RedirectedConnection {
                routing_token: Some("16777343.15629.0000".to_owned()),
                redirected_session_id: Some(7),
                password_cookie: Some(COOKIE.to_vec()),
            }
        );

        input.request_close();
        let _ = tokio::time::timeout(Duration::from_secs(5), client_task).await;
        server_task.abort();
    }))
    .await;
}

// Redirection preserves the client's port, so route requests by the protocols they offer.
async fn redirection_proxy(broker: SocketAddr, target: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    use ironrdp::pdu::nego::{ConnectionRequest, SecurityProtocol};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(result) = connections.join_next(), if !connections.is_empty() => result.unwrap(),
                incoming = listener.accept() => {
                    let (mut client, _) = incoming.unwrap();
                    connections.spawn(async move {
                        let mut header = [0; 4];
                        client.read_exact(&mut header).await.unwrap();
                        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                        let mut request = vec![0; length];
                        request[..4].copy_from_slice(&header);
                        client.read_exact(&mut request[4..]).await.unwrap();
                        let protocol = decode::<X224<ConnectionRequest>>(&request).unwrap().0.protocol;
                        let destination = if protocol.contains(SecurityProtocol::RDSTLS) {
                            target
                        } else {
                            broker
                        };
                        let mut server = TcpStream::connect(destination).await.unwrap();
                        server.write_all(&request).await.unwrap();
                        if let Err(error) = tokio::io::copy_bidirectional(&mut client, &mut server).await {
                            assert!(matches!(
                                error.kind(),
                                std::io::ErrorKind::ConnectionAborted
                                    | std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::UnexpectedEof
                            ));
                        }
                    });
                }
            }
        }
    });
    (address, task)
}

// oracle: spec MS-RDPBCGR §5.4.5.3.1
// The reported certificate authenticates the target before the RDSTLS password is sent.
#[tokio::test]
async fn rdstls_redirection_rejects_an_unreported_tls_certificate_before_authentication() {
    use ironrdp::pdu::nego::{ConnectionConfirm, ConnectionRequest, ResponseFlags, SecurityProtocol};
    use ironrdp::pdu::rdp::rdstls::{RDSTLS_VERSION_1, RdstlsCapabilities};
    use ironrdp::pdu::rdp::server_redirection::{
        ServerRedirectionFlags, ServerRedirectionPdu, TargetCertificateContainer,
    };
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let identity = test_tls_identity();
    let reported_certificate = identity.certs[0].to_vec();
    let acceptor = identity.make_acceptor().unwrap();
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let redirection_handle = server.server_redirection_handle();
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await.unwrap() });
        let server_addr = local_addr_of(&ev).await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let (proxy_addr, proxy_task) = redirection_proxy(server_addr, listener.local_addr().unwrap()).await;
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
            tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
        );
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(
            tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
                tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap(),
        ));
        let target = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).await.unwrap();
            let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
            let mut request = vec![0; length];
            request[..4].copy_from_slice(&header);
            stream.read_exact(&mut request[4..]).await.unwrap();
            assert_eq!(
                decode::<X224<ConnectionRequest>>(&request).unwrap().0.protocol,
                SecurityProtocol::RDSTLS | SecurityProtocol::SSL
            );
            stream
                .write_all(
                    &encode_vec(&X224(ConnectionConfirm::Response {
                        flags: ResponseFlags::empty(),
                        protocol: SecurityProtocol::RDSTLS,
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
            let mut stream = tls.accept(stream).await.unwrap();
            if let Err(error) = stream
                .write_all(
                    &encode_vec(&RdstlsCapabilities {
                        supported_versions: RDSTLS_VERSION_1,
                    })
                    .unwrap(),
                )
                .await
            {
                assert!(matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ));
                return;
            }

            let mut request = [0; 256];
            match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut request)).await {
                Ok(Ok(0)) => {}
                Ok(Err(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::UnexpectedEof
                    ) => {}
                other => panic!("target received authentication data or did not disconnect: {other:?}"),
            }
        });

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", proxy_addr.port()))
            .with_username(HYBRID_USER)
            .with_password(HYBRID_PASSWORD)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
            .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .build()
            .unwrap();
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let client_task = tokio::task::spawn_local(client.run());
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match output_rx.recv().await.unwrap() {
                    RdpOutputEvent::Connected => {
                        redirection_handle
                            .redirect(ServerRedirectionPdu {
                                session_id: 7,
                                flags: ServerRedirectionFlags::PASSWORD_IS_PK_ENCRYPTED,
                                target_net_address: Some("127.0.0.1".into()),
                                password: Some(b"encrypted-password".to_vec()),
                                redirection_guid: Some(b"guid".to_vec()),
                                target_certificate: Some(TargetCertificateContainer::from_certificate_der(
                                    reported_certificate.clone(),
                                )),
                                ..ServerRedirectionPdu::default()
                            })
                            .unwrap();
                    }
                    RdpOutputEvent::ConnectionFailure(error) => {
                        assert!(
                            matches!(
                                error.kind(),
                                ironrdp_connector::ConnectorErrorKind::Reason(reason)
                                    if reason == "the RDSTLS redirection target presented a certificate other than the one the redirecting server reported"
                            ),
                            "unexpected connection failure: {error:?}"
                        );
                        break;
                    }
                    RdpOutputEvent::Terminated(result) => panic!("client terminated: {result:?}"),
                    _ => {}
                }
            }
            target.await.unwrap();
        })
        .await
        .expect("client rejects the target promptly");
        client_task.await.unwrap();
        server_task.abort();
        proxy_task.abort();
        assert!(proxy_task.await.unwrap_err().is_cancelled());
    }))
    .await;
}

/// Redirects a strictly validating `RdpClient` to `localhost`, whose self-signed test certificate fails validation,
/// and reports whether the client connected to the target.
///
/// The client's own validation callback accepts the redirecting server's endpoint only, so the target is accepted only
/// through the certificate the Server Redirection PDU reports, when `report_certificate` is set.
async fn follows_redirection_under_strict_validation(report_certificate: bool) -> bool {
    use ironrdp::pdu::rdp::server_redirection::{ServerRedirectionPdu, TargetCertificateContainer};
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{RdpClient, RdpOutputEvent};

    let identity = test_tls_identity();
    let certificate = identity.certs[0].to_vec();
    let acceptor = identity.make_acceptor().expect("failed to build TLS acceptor");
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: true,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let redirection_handle = server.server_redirection_handle();
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;

        let redirecting_endpoint = format!("127.0.0.1:{}", server_addr.port());
        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", server_addr.port()))
            .with_username(HYBRID_USER)
            .with_password(HYBRID_PASSWORD)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
            .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict)
            .with_certificate_validation_callback(Arc::new(move |_certificate: &[u8], endpoint: &str, _error: &str| {
                endpoint == redirecting_endpoint
            }))
            .build()
            .expect("client configuration");
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());

        let mut connections = 0;
        let mut redirected = false;
        let reconnected = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match output_rx.recv().await.expect("the client is running") {
                    RdpOutputEvent::Connected => {
                        connections += 1;
                        if connections == 2 {
                            return true;
                        }
                        redirection_handle
                            .redirect(ServerRedirectionPdu {
                                session_id: 1,
                                target_net_address: Some("127.0.0.1".into()),
                                target_fqdn: Some("localhost".into()),
                                target_certificate: report_certificate
                                    .then(|| TargetCertificateContainer::from_certificate_der(certificate.clone())),
                                ..ServerRedirectionPdu::default()
                            })
                            .expect("the server is running");
                    }
                    RdpOutputEvent::ServerRedirected { .. } => redirected = true,
                    RdpOutputEvent::ConnectionFailure(error) => {
                        let error = format!("{error:?}");
                        assert!(error.contains("TLS upgrade"), "unexpected connection failure: {error}");
                        return false;
                    }
                    RdpOutputEvent::Terminated(result) => unreachable!("the session ended: {result:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the client connects or fails");
        assert!(redirected, "the client follows the redirection");

        input.request_close();
        let _ = tokio::time::timeout(Duration::from_secs(5), client_task).await;
        server_task.abort();
        reconnected
    }))
    .await
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// TargetCertificate "encapsulates the X.509 certificate of the target server".
#[tokio::test]
async fn strict_validation_accepts_the_target_certificate_the_redirecting_server_reports() {
    assert!(follows_redirection_under_strict_validation(true).await);
}

// oracle: spec MS-RDPBCGR §2.2.13.1
// Without a TargetCertificate, the target's certificate is trusted only as any other is, and neither the strict
// validation nor the client's callback trusts it.
#[tokio::test]
async fn strict_validation_rejects_an_unreported_target_certificate() {
    assert!(!follows_redirection_under_strict_validation(false).await);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-client/PROTOCOL.md §Overall connection timeout (each connection, including a redirection target, gets the full duration again)
// oracle: mutant redirection target bounded by the deadline of the client's first connection
#[tokio::test]
async fn a_silent_redirection_target_fails_at_the_full_connection_timeout() {
    use ironrdp::pdu::rdp::server_redirection::ServerRedirectionPdu;
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{ConnectionTimeout, RdpClient, RdpOutputEvent};

    let timeout = Duration::from_secs(2);
    let (mut server, _display_tx) = hybrid_server();
    let redirection_handle = server.server_redirection_handle();
    let ev = server.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let _ = server.run().await;
        });
        let server_addr = local_addr_of(&ev).await;
        // Redirection keeps the client's port, so a relay forwards the first connection to the server and holds the
        // redirected one without answering.
        let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind the relay");
        let relay_port = relay.local_addr().expect("relay address").port();
        let relay_task = tokio::spawn(async move {
            let (mut client, _) = relay.accept().await.expect("accept the first connection");
            tokio::spawn(async move {
                let mut server = TcpStream::connect(server_addr).await.expect("connect to the server");
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
            let (_silent, _) = relay.accept().await.expect("accept the redirected connection");
            core::future::pending::<()>().await;
        });

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", relay_port))
            .with_username(HYBRID_USER)
            .with_password(HYBRID_PASSWORD)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
            .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .with_connection_timeout(timeout)
            .build()
            .expect("client configuration");
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let client_task = tokio::task::spawn_local(client.run());

        let (redirected_at, error) = tokio::time::timeout(Duration::from_secs(20), async {
            let mut redirected_at = None;
            loop {
                match output_rx.recv().await.expect("the client is running") {
                    RdpOutputEvent::Connected => {
                        assert!(redirected_at.is_none(), "the client connected to the silent target");
                        // The session outlives the first connection's deadline before the server redirects it.
                        tokio::time::sleep(timeout + Duration::from_secs(1)).await;
                        redirection_handle
                            .redirect(ServerRedirectionPdu {
                                session_id: 1,
                                target_net_address: Some("127.0.0.1".into()),
                                ..ServerRedirectionPdu::default()
                            })
                            .expect("the server is running");
                    }
                    RdpOutputEvent::ServerRedirected { .. } => redirected_at = Some(Instant::now()),
                    RdpOutputEvent::ConnectionFailure(error) => {
                        return (redirected_at.expect("the client follows the redirection"), error);
                    }
                    RdpOutputEvent::Terminated(result) => unreachable!("the session ended: {result:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the redirected connection times out");
        let elapsed = redirected_at.elapsed();

        // The client reports the redirection just before it connects to the target, which starts the target's timer.
        let early = Duration::from_millis(500);
        assert!(
            timeout.saturating_sub(early) <= elapsed && elapsed < timeout + Duration::from_secs(5),
            "the target failed {elapsed:?} after the redirection: {error}"
        );
        let timed_out = error
            .source()
            .and_then(|source| source.downcast_ref::<ConnectionTimeout>())
            .unwrap_or_else(|| panic!("the error's source names the timeout: {error}"));
        assert_eq!(timed_out.timeout(), timeout);
        assert_eq!(timed_out.disconnect_reason(), 264);

        let _ = tokio::time::timeout(Duration::from_secs(5), client_task).await;
        relay_task.abort();
        server_task.abort();
    }))
    .await;
}

/// Level and message of the "Connection ended" events that `ironrdp_server::server`
/// logs while it is the default subscriber of the test's thread.
#[derive(Clone, Default)]
struct ServerLog(Arc<StdMutex<Vec<(tracing::Level, String)>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ServerLog {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(String);

        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }

        if event.metadata().target() != "ironrdp_server::server" {
            return;
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        if message.0.starts_with("Connection ended") {
            self.0.lock().unwrap().push((*event.metadata().level(), message.0));
        }
    }
}

/// Runs `server` while `client` connects to it, and returns the log events of
/// the connection's end.
async fn connection_end_log<F>(
    mut server: RdpServer,
    client: impl FnOnce(SocketAddr) -> F,
) -> Vec<(tracing::Level, String)>
where
    F: Future<Output = ()>,
{
    use tracing_subscriber::layer::SubscriberExt as _;

    let log = ServerLog::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));
    let handle = server.handle().clone();
    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        client(addr).await;
        while log.0.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.quit("test done").unwrap();
        server_task.await.unwrap().unwrap();
        log.0.lock().unwrap().clone()
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("the server logs \"Connection ended\" and stops; check the message that `ServerLog` matches")
}

/// The client configuration of [`hybrid_client_config`], with a wrong password.
fn wrong_password_client_config() -> connector::Config {
    connector::Config {
        credentials: connector::Credentials::UsernamePassword {
            username: HYBRID_USER.into(),
            password: "wrong password".into(),
        },
        ..default_client_config()
    }
}

/// Asserts that the server logged the connection's end once, below ERROR.
fn assert_not_logged_as_an_error(log: &[(tracing::Level, String)]) {
    assert_eq!(log.len(), 1, "{log:?}");
    for (level, message) in log {
        assert_ne!(*level, tracing::Level::ERROR, "{message}");
    }
}

// oracle: regression #2392
#[tokio::test]
async fn a_refused_credssp_logon_is_not_logged_as_an_error() {
    let (server, _display_tx) = hybrid_server();
    let log = connection_end_log(server, |addr| async move {
        let result = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(wrong_password_client_config(), client_addr),
            |stream| stream,
        )
        .await;
        assert!(result.is_err(), "the logon is refused");
    })
    .await;
    assert_not_logged_as_an_error(&log);
}

// oracle: regression #2392
#[tokio::test]
async fn a_refused_tls_logon_is_not_logged_as_an_error() {
    let acceptor = test_tls_identity()
        .make_acceptor()
        .expect("failed to build TLS acceptor");
    let (_display_tx, display_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_tls(acceptor)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(display_rx)),
            offers_display_control: false,
        })
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let log = connection_end_log(server, |addr| async move {
        let config = connector::Config {
            enable_credssp: false,
            ..wrong_password_client_config()
        };
        let result = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(config, client_addr),
            |stream| stream,
        )
        .await;
        assert!(result.is_err(), "the logon is refused");
    })
    .await;
    assert_not_logged_as_an_error(&log);
}

// oracle: regression #2392
#[tokio::test]
async fn a_security_protocol_mismatch_is_not_logged_as_an_error() {
    let (server, _display_tx) = hybrid_server();
    let log = connection_end_log(server, |addr| async move {
        let tcp_stream = TcpStream::connect(addr).await.expect("TCP connect");
        let client_addr = tcp_stream.local_addr().expect("local_addr");
        let mut framed = ironrdp_tokio::TokioFramed::new(tcp_stream);
        let mut connector = connector::ClientConnector::new(
            connector::Config {
                enable_credssp: false,
                ..hybrid_client_config()
            },
            client_addr,
        );
        let result = ironrdp_async::connect_begin(&mut framed, &mut connector).await;
        assert!(result.is_err(), "the server requires CredSSP");
    })
    .await;
    assert_not_logged_as_an_error(&log);
}

// oracle: regression #2392
#[tokio::test]
async fn a_connection_closed_before_the_handshake_is_not_logged_as_an_error() {
    let (server, _display_tx) = hybrid_server();
    let log = connection_end_log(server, |addr| async move {
        drop(TcpStream::connect(addr).await.expect("TCP connect"));
    })
    .await;
    assert_not_logged_as_an_error(&log);
}

// oracle: regression #2392
#[tokio::test]
async fn a_client_that_closes_its_session_is_not_logged_as_an_error() {
    let (server, _display_tx) = hybrid_server();
    let log = connection_end_log(server, |addr| async move {
        let (framed, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;
        drop(framed);
    })
    .await;
    assert_not_logged_as_an_error(&log);
}

// oracle: mutant (serve logs a connection-ending server fault at ERROR, or does not pass its error to on_disconnected)
#[tokio::test]
async fn a_server_fault_is_not_logged_as_an_error_and_reaches_on_disconnected() {
    struct ErrorRecorder(Arc<StdMutex<Vec<bool>>>);

    impl server::ConnectionHandler for ErrorRecorder {
        fn on_disconnected(
            &mut self,
            _peer: SocketAddr,
            _duration: Duration,
            error: Option<&server::ServerError>,
        ) -> server::PostConnectionAction {
            self.0.lock().unwrap().push(error.is_some());
            server::PostConnectionAction::Continue
        }
    }

    let errors = Arc::new(StdMutex::new(Vec::new()));
    let identity = test_tls_identity();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(identity.make_acceptor().unwrap(), identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(FailingDisplay { error_info: None })
        .with_connection_handler(Some(Box::new(ErrorRecorder(Arc::clone(&errors)))))
        .build();
    server.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let log = connection_end_log(server, |addr| async move {
        let _ = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
            |stream| stream,
        )
        .await;
    })
    .await;
    assert_not_logged_as_an_error(&log);
    assert_eq!(*errors.lock().unwrap(), [true]);
}

// oracle: reference FreeRDP/FreeRDP@12d8399cf44c:libfreerdp/core/connection.c
// A reconnection after an RDSTLS redirection starts at the first server to obtain a fresh password.
#[tokio::test]
async fn resize_after_rdstls_redirection_reconnects_to_the_broker() {
    use ironrdp::pdu::rdp::server_redirection::{
        ServerRedirectionFlags, ServerRedirectionPdu, TargetCertificateContainer,
    };
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpOutputEvent};

    let identity = test_tls_identity();
    let certificate = identity.certs[0].to_vec();
    let (broker_connections, mut broker_rx) = mpsc::unbounded_channel();
    let (_broker_display_tx, broker_display_rx) = mpsc::unbounded_channel();
    let mut broker = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(identity.make_acceptor().unwrap(), identity.pub_key)
        .with_input_handler(TestInputHandler)
        .with_display_handler(TestDisplay {
            rx: Arc::new(Mutex::new(broker_display_rx)),
            offers_display_control: false,
        })
        .with_connection_handler(Some(Box::new(RedirectionRecorder(broker_connections))))
        .build();
    broker.set_credentials(Some(server::Credentials {
        username: HYBRID_USER.into(),
        password: HYBRID_PASSWORD.into(),
        domain: None,
    }));
    let redirection_handle = broker.server_redirection_handle();
    let broker_events = broker.event_sender().clone();

    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let broker_task = tokio::task::spawn_local(async move { broker.run().await.unwrap() });
        let address = local_addr_of(&broker_events).await;
        let identity = test_tls_identity();
        let (target_connections, mut target_rx) = mpsc::unbounded_channel();
        let (_target_display_tx, target_display_rx) = mpsc::unbounded_channel();
        let mut target = RdpServer::builder()
            .with_addr(([127, 0, 0, 1], 0))
            .with_tls(identity.make_acceptor().unwrap())
            .with_input_handler(TestInputHandler)
            .with_display_handler(TestDisplay {
                rx: Arc::new(Mutex::new(target_display_rx)),
                offers_display_control: false,
            })
            .with_connection_handler(Some(Box::new(RedirectionRecorder(target_connections))))
            .build();
        let target_events = target.event_sender().clone();
        let target_task = tokio::task::spawn_local(async move { target.run().await.unwrap() });
        let target_address = local_addr_of(&target_events).await;
        let (proxy_address, proxy_task) = redirection_proxy(address, target_address).await;

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", proxy_address.port()))
            .with_username(HYBRID_USER)
            .with_password(HYBRID_PASSWORD)
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_clipboard(ironrdp_client::config::ClipboardType::Disable)
            .with_certificate_validation(ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .build()
            .unwrap();
        let (output_tx, mut output_rx) = ironrdp_client::output_channel::output_channel(64);
        let client = RdpClient::new(config, output_tx);
        let input = client.input_sender();
        let client_task = tokio::task::spawn_local(client.run());
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut connections = 0;
            loop {
                match output_rx.recv().await.unwrap() {
                    RdpOutputEvent::Connected => {
                        connections += 1;
                        match connections {
                            1 => {
                                broker_rx.recv().await.unwrap();
                                redirection_handle
                                    .redirect(ServerRedirectionPdu {
                                        session_id: 7,
                                        flags: ServerRedirectionFlags::PASSWORD_IS_PK_ENCRYPTED,
                                        target_net_address: Some("127.0.0.1".into()),
                                        password: Some(b"encrypted-password".to_vec()),
                                        redirection_guid: Some(b"guid".to_vec()),
                                        target_certificate: Some(TargetCertificateContainer::from_certificate_der(
                                            certificate.clone(),
                                        )),
                                        ..ServerRedirectionPdu::default()
                                    })
                                    .unwrap();
                            }
                            2 => {
                                assert_eq!(target_rx.recv().await.unwrap().redirected_session_id, Some(7));
                                input
                                    .try_send(RdpInputEvent::Resize {
                                        width: 1280,
                                        height: 720,
                                        scale_factor: 100,
                                        physical_size: None,
                                    })
                                    .unwrap();
                            }
                            3 => {
                                let connection = broker_rx.recv().await.unwrap();
                                assert_eq!(connection.redirected_session_id, None);
                                assert_eq!(connection.password_cookie, None);
                                break;
                            }
                            _ => unreachable!(),
                        }
                    }
                    RdpOutputEvent::ConnectionFailure(error) => panic!("connection failed: {error:?}"),
                    RdpOutputEvent::Terminated(result) => panic!("session terminated: {result:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("client reconnects through the broker");
        input.request_close();
        client_task.await.unwrap();
        target_task.abort();
        broker_task.abort();
        proxy_task.abort();
        assert!(proxy_task.await.unwrap_err().is_cancelled());
    }))
    .await;
}

/// Records each `on_authenticated` call, and counts `on_connection_info` calls.
#[derive(Default)]
struct AuthOutcomes {
    outcomes: StdMutex<Vec<(bool, Option<String>)>>,
    activations: AtomicUsize,
}

struct AuthRecorder(Arc<AuthOutcomes>);

impl server::ConnectionHandler for AuthRecorder {
    fn on_authenticated(&mut self, success: bool, reason: Option<&str>) {
        self.0
            .outcomes
            .lock()
            .unwrap()
            .push((success, reason.map(str::to_owned)));
    }

    fn on_connection_info(&mut self, _info: &server::ConnectionInfo) {
        self.0.activations.fetch_add(1, Ordering::SeqCst);
    }
}

impl AuthOutcomes {
    fn outcomes(&self) -> Vec<(bool, Option<String>)> {
        self.outcomes.lock().unwrap().clone()
    }
}

/// Runs `server` and one `client` against it, then returns what the handler recorded once `done` holds.
async fn auth_outcomes_for<F, Fut>(
    mut server: RdpServer,
    recorded: Arc<AuthOutcomes>,
    done: impl Fn(&AuthOutcomes) -> bool,
    client: F,
) -> (Vec<(bool, Option<String>)>, usize)
where
    F: FnOnce(SocketAddr) -> Fut,
    Fut: Future<Output = ()>,
{
    let handle = server.handle().clone();
    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        client(addr).await;
        let called = poll_until(|| done(&recorded)).await;
        server_task.abort();
        assert!(
            called,
            "the handler was not called in time: {:?}, {} activation(s)",
            recorded.outcomes(),
            recorded.activations.load(Ordering::SeqCst)
        );
        (recorded.outcomes(), recorded.activations.load(Ordering::SeqCst))
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("test timed out")
}

// oracle: mutant dropping the `on_authenticated` call after `accept_credssp_with`, or reporting the wrong outcome.
#[tokio::test]
async fn on_authenticated_reports_a_successful_credssp_logon() {
    let recorded = Arc::new(AuthOutcomes::default());
    let (server, _display_tx) = hybrid_server_with(Some(Box::new(AuthRecorder(Arc::clone(&recorded)))));
    let (outcomes, activations) = auth_outcomes_for(
        server,
        recorded,
        |r| !r.outcomes().is_empty() && r.activations.load(Ordering::SeqCst) == 1,
        |addr| async move {
            let (client, _) = connect_client(addr, |client_addr| {
                connector::ClientConnector::new(hybrid_client_config(), client_addr)
            })
            .await;
            // Keep the session until the handler has seen the activation.
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(client);
        },
    )
    .await;
    assert_eq!(outcomes, vec![(true, None)]);
    assert_eq!(activations, 1);
}

// oracle: mutant reporting only successes (the audit gap `on_connection_info` leaves), or reporting no reason.
#[tokio::test]
async fn on_authenticated_reports_a_refused_credssp_logon_with_a_reason() {
    let recorded = Arc::new(AuthOutcomes::default());
    let (server, _display_tx) = hybrid_server_with(Some(Box::new(AuthRecorder(Arc::clone(&recorded)))));
    let (outcomes, activations) = auth_outcomes_for(
        server,
        recorded,
        |r| !r.outcomes().is_empty(),
        |addr| async move {
            let result = connect_client_with(
                addr,
                |client_addr| connector::ClientConnector::new(wrong_password_client_config(), client_addr),
                |stream| stream,
            )
            .await;
            assert!(result.is_err(), "the logon is refused");
        },
    )
    .await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let (success, reason) = &outcomes[0];
    assert!(!success);
    assert!(
        reason.as_deref().is_some_and(|r| !r.is_empty()),
        "a refusal carries a reason"
    );
    assert_eq!(activations, 0, "a refused client never activates");
}

// oracle: mutant calling `on_authenticated` outside the CredSSP branch (TLS-only security has no verdict).
#[tokio::test]
async fn on_authenticated_is_not_called_without_credssp() {
    let recorded = Arc::new(AuthOutcomes::default());
    let (server, _display_tx) = handler_server(
        Box::new(AuthRecorder(Arc::clone(&recorded))),
        server::ConnectionPolicy::Queue,
    );
    let (outcomes, activations) = auth_outcomes_for(
        server,
        recorded,
        |r| r.activations.load(Ordering::SeqCst) == 1,
        |addr| async move {
            let (client, _) = connect_client(addr, |client_addr| {
                connector::ClientConnector::new(default_client_config(), client_addr)
            })
            .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(client);
        },
    )
    .await;
    assert_eq!(activations, 1);
    assert!(outcomes.is_empty(), "{outcomes:?}");
}

// oracle: mutant setting the observer only on the accept-loop path, leaving embedders that call
// `run_connection` directly without the hook (#1484, point 3).
#[tokio::test]
async fn on_authenticated_reaches_an_embedder_calling_run_connection() {
    let recorded = Arc::new(AuthOutcomes::default());
    let (mut server, _display_tx) = hybrid_server_with(Some(Box::new(AuthRecorder(Arc::clone(&recorded)))));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = server.run_connection(stream).await;
        });
        let result = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(wrong_password_client_config(), client_addr),
            |stream| stream,
        )
        .await;
        assert!(result.is_err(), "the logon is refused");
        assert!(
            poll_until(|| !recorded.outcomes().is_empty()).await,
            "not called in time"
        );
        server_task.abort();
        recorded.outcomes()
    }));
    let outcomes = tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("test timed out");
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert!(!outcomes[0].0);
}

/// Refuses every logon as locked out, and records the peers it was asked about.
struct LockOut(Arc<StdMutex<Vec<SocketAddr>>>);

impl server::ConnectionHandler for LockOut {
    fn logon_refusal(&mut self, peer: SocketAddr) -> Option<server::NStatusCode> {
        self.0.lock().unwrap().push(peer);
        Some(server::NStatusCode::ACCOUNT_LOCKED_OUT)
    }
}

/// Refuses every logon but the first as locked out.
struct LockOutAfterFirst(Arc<AtomicUsize>);

impl server::ConnectionHandler for LockOutAfterFirst {
    fn logon_refusal(&mut self, _peer: SocketAddr) -> Option<server::NStatusCode> {
        (self.0.fetch_add(1, Ordering::SeqCst) > 0).then_some(server::NStatusCode::ACCOUNT_LOCKED_OUT)
    }
}

/// The NTSTATUS code that the server sent in the CredSSP error that ended a client's logon.
fn credssp_status<T>(result: connector::ConnectorResult<T>) -> Option<server::NStatusCode> {
    match result.err()?.kind() {
        ironrdp_connector::ConnectorErrorKind::Credssp(error) => error.nstatus,
        _ => None,
    }
}

// oracle: spec MS-CSSP §2.2.1 (errorCode carries the NTSTATUS failure code to the client)
// oracle: mutant not asking `logon_refusal` for a connection from the accept loop
#[tokio::test]
async fn logon_refusal_refuses_a_correct_password_with_its_status() {
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let (mut server, _display_tx) = hybrid_server_with(Some(Box::new(LockOut(Arc::clone(&asked)))));
    let handle = server.handle().clone();
    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let result = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
            |stream| stream,
        )
        .await;
        server_task.abort();
        assert_eq!(credssp_status(result), Some(server::NStatusCode::ACCOUNT_LOCKED_OUT));
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("test timed out");

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].ip().is_loopback(),
        "asked with the client's address: {asked:?}"
    );
}

// oracle: mutant not asking `logon_refusal` for a newcomer that would preempt the live session
#[tokio::test]
async fn logon_refusal_refuses_a_preempting_newcomer() {
    let asked = Arc::new(AtomicUsize::new(0));
    let (mut server, _display_tx) = hybrid_server_with(Some(Box::new(LockOutAfterFirst(Arc::clone(&asked)))));
    let handle = server.handle().clone();
    let local = tokio::task::LocalSet::new();
    let test = Box::pin(local.run_until(async move {
        let server_task = tokio::task::spawn_local(async move { server.run().await });
        let addr = handle.local_addr().await.unwrap().unwrap();
        let (mut first, _) = connect_client(addr, |client_addr| {
            connector::ClientConnector::new(hybrid_client_config(), client_addr)
        })
        .await;
        first
            .read_pdu()
            .await
            .expect("the incumbent's logon notification, sent at activation");

        let second = connect_client_with(
            addr,
            |client_addr| connector::ClientConnector::new(hybrid_client_config(), client_addr),
            |stream| stream,
        )
        .await;
        assert_eq!(credssp_status(second), Some(server::NStatusCode::ACCOUNT_LOCKED_OUT));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), first.read_pdu())
                .await
                .is_err(),
            "the live session must carry on"
        );
        server_task.abort();
    }));
    tokio::time::timeout(Duration::from_secs(15), test)
        .await
        .expect("test timed out");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}
