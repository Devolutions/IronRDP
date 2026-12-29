use core::any::TypeId;
use core::net::Ipv4Addr;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_async::FramedWrite;
use ironrdp_core::{ReadCursor, decode_cursor, encode_vec};
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::x224::X224;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    Boolean, CapabilityMessage, ClientNameRequest, ClientNameRequestUnicodeFlag, CoreCapability, CoreCapabilityKind,
    FileInformationClass, FileStandardInformation, VERSION_MINOR_RDP51, VersionAndIdPdu, VersionAndIdPduKind,
};
use ironrdp_rdpdr::server::{NoopRdpdrServerBackend, RdpdrServer};
use ironrdp_server::{RdpServer, RdpdrServerMessage, ServerEvent, drive_static_channel_events};
use ironrdp_svc::{StaticChannelSet, SvcProcessor as _};
use ironrdp_tokio::TokioFramed;
use rstest::rstest;
use tokio::io::AsyncReadExt as _;

use crate::static_channel::stage;

const RDPDR_CHANNEL_ID: u16 = 1004;

fn server() -> RdpServer {
    RdpServer::builder()
        .with_addr((Ipv4Addr::LOCALHOST, 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .build()
}

fn announce_reply() -> Vec<u8> {
    encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor: VERSION_MINOR_RDP51,
        client_id: 0,
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    }))
    .unwrap()
}

/// A server the client has taken through the initialization sequence, so it accepts drive I/O.
fn active_rdpdr_server() -> RdpdrServer {
    let mut rdpdr = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    rdpdr.start().unwrap();
    rdpdr.process(&announce_reply()).unwrap();
    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "test-client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    rdpdr.process(&name_request).unwrap();
    let capability_response = encode_vec(&RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_drive()],
        kind: CoreCapabilityKind::ClientCoreCapabilityResponse,
    }))
    .unwrap();
    rdpdr.process(&capability_response).unwrap();
    rdpdr
}

fn rdpdr_channel(rdpdr: RdpdrServer) -> StaticChannelSet {
    let mut channels = StaticChannelSet::new();
    assert!(channels.insert(rdpdr).is_none());
    assert!(
        channels
            .attach_channel_id(TypeId::of::<RdpdrServer>(), RDPDR_CHANNEL_ID)
            .is_none()
    );
    channels
}

/// A connection on which a drive request can't be sent.
#[derive(Debug, Clone, Copy)]
enum Unsendable {
    NoRdpdrChannel,
    /// The client didn't join RDPDR, so the channel has no ID and was never started.
    NotJoined,
    InitializationUnfinished,
    InitializationRestarted,
}

fn unsendable_channels(case: Unsendable) -> StaticChannelSet {
    match case {
        Unsendable::NoRdpdrChannel => StaticChannelSet::new(),
        Unsendable::NotJoined => {
            let mut channels = StaticChannelSet::new();
            assert!(
                channels
                    .insert(RdpdrServer::new(Box::new(NoopRdpdrServerBackend)))
                    .is_none()
            );
            channels
        }
        Unsendable::InitializationUnfinished => {
            let mut rdpdr = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
            rdpdr.start().unwrap();
            rdpdr_channel(rdpdr)
        }
        Unsendable::InitializationRestarted => {
            let mut rdpdr = active_rdpdr_server();
            // A repeated Announce Reply restarts the initialization sequence.
            rdpdr.process(&announce_reply()).unwrap();
            rdpdr_channel(rdpdr)
        }
    }
}

async fn dispatch_and_capture(channels: StaticChannelSet, mut events: Vec<ServerEvent>) -> Vec<u8> {
    let (stream, mut peer) = tokio::io::duplex(64 * 1024);
    let mut transport = TokioFramed::new(stream);
    drive_static_channel_events(&mut server(), stage(channels), &mut events, &mut transport)
        .await
        .unwrap();
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    bytes
}

/// The `CompletionId` of each drive request written on the RDPDR channel, in the order they were written.
fn written_completion_ids(bytes: &[u8]) -> Vec<u32> {
    let mut frames = ReadCursor::new(bytes);
    let mut completion_ids = Vec::new();
    while !frames.is_empty() {
        let frame: X224<SendDataIndication<'_>> = decode_cursor(&mut frames).unwrap();
        assert_eq!(frame.0.channel_id, RDPDR_CHANNEL_ID);
        // oracle: spec MS-RDPBCGR §2.2.6.1.1 - the 4-byte length and 4-byte flags of the Channel PDU Header precede
        // the channel data.
        let request = &frame.0.user_data[8..];
        // oracle: spec MS-RDPEFS §2.2.1.4 - CompletionId follows the 4-byte Header, DeviceId and FileId in
        // DR_DEVICE_IOREQUEST.
        completion_ids.push(u32::from_le_bytes(request[12..16].try_into().unwrap()));
    }
    completion_ids
}

fn read_at(offset: u64) -> RdpdrServerMessage {
    RdpdrServerMessage::Read {
        device_id: 1,
        file_id: 7,
        length: 4,
        offset,
    }
}

fn recording_event(message: RdpdrServerMessage, reported: &Arc<Mutex<Vec<u32>>>) -> ServerEvent {
    let reported = Arc::clone(reported);
    ServerEvent::RdpdrWithCompletionId {
        message,
        is_current: Box::new(|| true),
        registered: Box::new(move |completion_id| reported.lock().unwrap().push(completion_id)),
    }
}

// oracle: spec MS-RDPEFS §2.2.1.5 - a completion's CompletionId "MUST match the CompletionId field in the
// DR_DEVICE_IOREQUEST header for the corresponding request", so the sender has to be given the value its request
// carries.
#[tokio::test]
async fn rdpdr_with_completion_id_reports_the_completion_id_its_request_carries() {
    let reported = Arc::new(Mutex::new(Vec::new()));
    let events = vec![
        recording_event(read_at(0), &reported),
        // A request sent without asking for its id still takes one.
        ServerEvent::Rdpdr(RdpdrServerMessage::Close {
            device_id: 1,
            file_id: 9,
        }),
        recording_event(read_at(4), &reported),
        recording_event(read_at(8), &reported),
    ];

    let written = written_completion_ids(&dispatch_and_capture(rdpdr_channel(active_rdpdr_server()), events).await);

    assert_eq!(written.len(), 4);
    assert_eq!(*reported.lock().unwrap(), [written[0], written[2], written[3]]);
}

// oracle: mutant admitting a queued request after its originating lifetime ends, consuming a CompletionId even when
// its PDU is discarded, or retaining its registered callback and keeping the canceled caller's waiter alive.
#[tokio::test]
async fn a_stale_queued_drive_request_does_not_change_the_wire_or_completion_correlation() {
    let baseline = dispatch_and_capture(
        rdpdr_channel(active_rdpdr_server()),
        vec![ServerEvent::Rdpdr(read_at(0)), ServerEvent::Rdpdr(read_at(8))],
    )
    .await;

    let lifetime = Arc::new(AtomicUsize::new(0));
    let (first_registered, mut first_waiter) = tokio::sync::oneshot::channel();
    let (replacement_registered, mut replacement_waiter) = tokio::sync::oneshot::channel();
    let (stale_registered, mut stale_waiter) = tokio::sync::oneshot::channel();
    let events = vec![
        {
            let current_lifetime = Arc::clone(&lifetime);
            let next_lifetime = Arc::clone(&lifetime);
            ServerEvent::RdpdrWithCompletionId {
                message: read_at(0),
                is_current: Box::new(move || current_lifetime.load(Ordering::Acquire) == 0),
                registered: Box::new(move |completion_id| {
                    let _ = first_registered.send(completion_id);
                    // The old request remains outstanding when its originating lifetime ends.
                    next_lifetime.store(1, Ordering::Release);
                }),
            }
        },
        {
            let lifetime = Arc::clone(&lifetime);
            ServerEvent::RdpdrWithCompletionId {
                message: read_at(4),
                is_current: Box::new(move || lifetime.load(Ordering::Acquire) == 0),
                registered: Box::new(move |completion_id| {
                    let _ = stale_registered.send(completion_id);
                }),
            }
        },
        {
            let lifetime = Arc::clone(&lifetime);
            ServerEvent::RdpdrWithCompletionId {
                message: read_at(8),
                is_current: Box::new(move || lifetime.load(Ordering::Acquire) == 1),
                registered: Box::new(move |completion_id| {
                    let _ = replacement_registered.send(completion_id);
                }),
            }
        },
    ];

    let written = dispatch_and_capture(rdpdr_channel(active_rdpdr_server()), events).await;

    // Both live requests keep exactly the wire representation and correlation they have without the stale event.
    assert_eq!(written, baseline);
    let completion_ids = written_completion_ids(&written);
    assert_eq!(completion_ids.len(), 2);
    assert_ne!(completion_ids[0], completion_ids[1]);
    assert_eq!(first_waiter.try_recv(), Ok(completion_ids[0]));
    assert_eq!(replacement_waiter.try_recv(), Ok(completion_ids[1]));
    // A canceled waiter can terminate immediately; it is neither called nor kept alive by channel registration.
    assert_eq!(
        stale_waiter.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
}

/// What a drive request's `registered` closure and the transport saw, in the order they saw it.
#[derive(Debug, PartialEq)]
enum Observed {
    Registered(u32),
    Written(u32),
}

/// A transport that logs the `CompletionId` of each drive request before it passes the write on.
struct LoggedTransport<T> {
    inner: T,
    log: Arc<Mutex<Vec<Observed>>>,
}

impl<T: FramedWrite> FramedWrite for LoggedTransport<T> {
    type WriteAllFut<'write>
        = T::WriteAllFut<'write>
    where
        Self: 'write;

    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
        let written = written_completion_ids(buf);
        self.log
            .lock()
            .unwrap()
            .extend(written.into_iter().map(Observed::Written));
        self.inner.write_all(buf)
    }
}

// oracle: mutant calling registered after the request's PDU has reached the transport, or not at all.
#[tokio::test]
async fn rdpdr_with_completion_id_registers_each_request_before_its_pdu_reaches_the_transport() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let registering = |message| {
        let log = Arc::clone(&log);
        ServerEvent::RdpdrWithCompletionId {
            message,
            is_current: Box::new(|| true),
            registered: Box::new(move |completion_id| log.lock().unwrap().push(Observed::Registered(completion_id))),
        }
    };
    let mut events = vec![
        registering(read_at(0)),
        registering(read_at(4)),
        registering(read_at(8)),
    ];
    // The peer stays open, so the writes succeed.
    let (stream, _peer) = tokio::io::duplex(64 * 1024);
    let mut transport = LoggedTransport {
        inner: TokioFramed::new(stream),
        log: Arc::clone(&log),
    };

    drive_static_channel_events(
        &mut server(),
        stage(rdpdr_channel(active_rdpdr_server())),
        &mut events,
        &mut transport,
    )
    .await
    .unwrap();

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 6, "{log:?}");
    for (position, observed) in log.iter().enumerate() {
        if let Observed::Written(completion_id) = observed {
            assert!(
                log[..position].contains(&Observed::Registered(*completion_id)),
                "request {completion_id} reached the transport before it was registered: {log:?}"
            );
        }
    }
}

// oracle: mutant calling registered for a request that isn't sent, or ending the connection because it isn't.
#[rstest]
#[case::no_rdpdr_channel(Unsendable::NoRdpdrChannel)]
#[case::not_joined(Unsendable::NotJoined)]
#[case::initialization_unfinished(Unsendable::InitializationUnfinished)]
#[case::initialization_restarted(Unsendable::InitializationRestarted)]
#[tokio::test]
async fn an_unsendable_drive_request_drops_registered_and_keeps_the_connection(#[case] case: Unsendable) {
    let reported = Arc::new(Mutex::new(Vec::new()));
    let events = vec![recording_event(read_at(0), &reported), ServerEvent::Rdpdr(read_at(4))];

    let written = dispatch_and_capture(unsendable_channels(case), events).await;

    assert!(written.is_empty());
    assert!(reported.lock().unwrap().is_empty());
    assert_eq!(
        Arc::strong_count(&reported),
        1,
        "registered was kept instead of dropped"
    );
}

// oracle: mutant calling registered for a request that has no encoding, or ending the connection because it has none.
#[tokio::test]
async fn an_unencodable_drive_request_drops_registered_and_keeps_the_connection() {
    let reported = Arc::new(Mutex::new(Vec::new()));
    // A Set Information request encodes only five classes, and the Standard class isn't one of them.
    let unencodable = RdpdrServerMessage::SetInformation {
        device_id: 1,
        file_id: 7,
        set_buffer: FileInformationClass::Standard(FileStandardInformation {
            allocation_size: 0,
            end_of_file: 0,
            number_of_links: 1,
            delete_pending: Boolean::False,
            directory: Boolean::False,
        }),
    };
    let events = vec![
        recording_event(unencodable, &reported),
        recording_event(read_at(0), &reported),
    ];

    let written = written_completion_ids(&dispatch_and_capture(rdpdr_channel(active_rdpdr_server()), events).await);

    // The request after it is still sent, and it alone is reported.
    assert_eq!(written.len(), 1);
    assert_eq!(*reported.lock().unwrap(), written);
    assert_eq!(
        Arc::strong_count(&reported),
        1,
        "registered was kept instead of dropped"
    );
}
