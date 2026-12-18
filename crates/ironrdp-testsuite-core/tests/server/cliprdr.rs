use core::any::TypeId;
use core::net::Ipv4Addr;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;
use core::time::Duration;
use std::sync::Arc;

use ironrdp_async::FramedWrite as _;
use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    Capabilities, ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, ClipboardPdu,
    ClipboardProtocolVersion, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, FormatList, LockDataId,
};
use ironrdp_cliprdr::{CliprdrClient, CliprdrServer};
use ironrdp_core::{DecodeError, DecodeErrorKind, ReadCursor, decode_cursor, encode_vec, impl_as_any};
use ironrdp_pdu::gcc::ClientNetworkData;
use ironrdp_pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason, SendDataIndication};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_server::{
    CliprdrServerFactory, RdpServer, ServerEvent, ServerEventSender, ServerResult, drive_static_channel_events,
};
use ironrdp_svc::{StaticChannelSet, StaticVirtualChannel, SvcProcessor as _, make_channel_definition};
use ironrdp_tokio::TokioFramed;
use rstest::rstest;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{mpsc, oneshot};

use super::acceptor::encode_send_data_request;
use super::dynamic_channel_factory::TestDisplay;
use super::stage;
use crate::svc::EXCEEDS_MAX_SIZE;

const CLIPBOARD_CHANNEL_ID: u16 = 1004;

/// A backend that ignores every clipboard event and asks for the given message limit.
#[derive(Debug)]
struct SilentBackend(Option<usize>);

impl_as_any!(SilentBackend);

impl CliprdrBackend for SilentBackend {
    fn temporary_directory(&self) -> &str {
        "."
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
    }

    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, _: &[ClipboardFormat]) {}
    fn on_format_data_request(&mut self, _: FormatDataRequest) {}
    fn on_format_data_response(&mut self, _: FormatDataResponse<'_>) {}
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}

    fn max_message_size(&self) -> Option<usize> {
        self.0
    }
}

fn server() -> RdpServer {
    RdpServer::builder()
        .with_addr((Ipv4Addr::LOCALHOST, 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .build()
}

async fn assert_pending(future: Pin<&mut impl Future>) {
    let mut future = future;
    core::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

async fn drain_write<T>(
    peer: &mut tokio::io::DuplexStream,
    bytes: &mut Vec<u8>,
    mut dispatch: Pin<&mut impl Future<Output = ServerResult<T>>>,
) -> T {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                sent = &mut dispatch => break sent.unwrap(),
                read = peer.read_buf(bytes) => assert_ne!(read.unwrap(), 0),
            }
        }
    })
    .await
    .unwrap()
}

fn count_frames(bytes: &[u8]) -> usize {
    let mut frames = ReadCursor::new(bytes);
    let mut count = 0;
    while !frames.is_empty() {
        let _: X224<SendDataIndication<'_>> = decode_cursor(&mut frames).unwrap();
        count += 1;
    }
    count
}

// oracle: mutant writing or mutating CLIPRDR state when a guarded clipboard offer is invalidated behind an earlier event.
#[tokio::test]
async fn invalidated_clipboard_offer_is_discarded_after_preceding_event() {
    let mut cliprdr = CliprdrServer::new(Box::new(SilentBackend(None)));
    cliprdr.start().unwrap();
    let client_caps = ClipboardPdu::Capabilities(Capabilities::new(
        ClipboardProtocolVersion::V2,
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED,
    ));
    cliprdr.process(&encode_vec(&client_caps).unwrap()).unwrap();
    let initial_formats = ClipboardPdu::FormatList(FormatList::new_unicode(&[], true).unwrap());
    cliprdr.process(&encode_vec(&initial_formats).unwrap()).unwrap();

    let mut channels = StaticChannelSet::new();
    channels.insert(cliprdr);
    channels.attach_channel_id(TypeId::of::<CliprdrServer>(), CLIPBOARD_CHANNEL_ID);

    let blocker = ServerEvent::Clipboard(ClipboardMessage::SendInitiateFileCopy(vec![FileDescriptor::new(
        "active.txt",
    )]));
    let current = Arc::new(AtomicBool::new(true));
    let event_current = Arc::clone(&current);
    let (completion, mut processed) = oneshot::channel();
    let event = ServerEvent::ClipboardWithValidity {
        message: ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]),
        completion,
        is_current: Box::new(move || event_current.load(Ordering::Acquire)),
    };

    let (stream, mut peer) = tokio::io::duplex(1);
    let mut transport = TokioFramed::new(stream);
    let mut bytes = Vec::new();
    let mut channels = {
        let mut server = server();
        let mut events = vec![blocker, event];
        let dispatch = drive_static_channel_events(&mut server, stage(channels), &mut events, &mut transport);
        tokio::pin!(dispatch);
        assert_pending(dispatch.as_mut()).await;
        assert_eq!(processed.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        current.store(false, Ordering::Release);

        drain_write(&mut peer, &mut bytes, dispatch.as_mut()).await
    };
    drop(transport);
    peer.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(
        count_frames(&bytes),
        1,
        "invalidated clipboard offer escaped after preceding event"
    );
    assert!(
        processed.await.is_err(),
        "discarded clipboard offer signaled completion"
    );

    // `initiate_copy` clears `local_file_list`; verify the discarded offer left the file list intact.
    let file_list_request = ClipboardPdu::FormatDataRequest(FormatDataRequest {
        format: ClipboardFormatId(0xC0FE),
    });
    let reply = channels
        .get_svc_processor_mut::<CliprdrServer>()
        .unwrap()
        .process(&encode_vec(&file_list_request).unwrap())
        .unwrap();
    assert_eq!(reply.len(), 1, "stored file list was cleared by a discarded offer");
}

struct LimitedClipboard(Option<usize>);

impl CliprdrBackendFactory for LimitedClipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(SilentBackend(self.0))
    }
}

impl ServerEventSender for LimitedClipboard {
    fn set_sender(&mut self, _: mpsc::UnboundedSender<ServerEvent>) {}
}

impl CliprdrServerFactory for LimitedClipboard {}

/// How a session ends on a server whose clipboard backend asks for `limit`, when the client starts a clipboard message
/// of `declared` bytes and then disconnects.
async fn session_after_clipboard_message_start(limit: Option<usize>, declared: u32) -> ServerResult<()> {
    let mut server = RdpServer::builder()
        .with_addr((Ipv4Addr::LOCALHOST, 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(TestDisplay)
        .with_cliprdr_factory(Some(Box::new(LimitedClipboard(limit))))
        .build();
    let (client, server_stream) = tokio::io::duplex(65536);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let clipboard = StaticVirtualChannel::new(CliprdrClient::new(Box::new(SilentBackend(None))));
        let activation = super::activation::play_client_with_network(
            &mut client,
            false,
            &[],
            None,
            Some(ClientNetworkData {
                channels: vec![make_channel_definition(&clipboard)],
            }),
        )
        .await;
        let [clipboard_id] = activation.static_channel_ids.as_slice() else {
            panic!("expected the clipboard channel alone");
        };
        let mut first_chunk = encode_vec(&ChannelPduHeader {
            length: declared,
            flags: ChannelControlFlags::FLAG_FIRST,
        })
        .unwrap();
        first_chunk.extend_from_slice(&[0; 8]);
        client
            .write_all(&encode_send_data_request(
                activation.user_channel_id,
                *clipboard_id,
                &first_chunk,
            ))
            .await
            .unwrap();
        // The server may already have closed the connection.
        let _ = client
            .write_all(
                &encode_vec(&X224(DisconnectProviderUltimatum {
                    reason: DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await;
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result
}

// oracle: mutant the clipboard channel not reporting the message limit its backend asks for.
#[tokio::test]
async fn a_clipboard_message_over_the_backend_limit_ends_the_session() {
    let error = session_after_clipboard_message_start(Some(1024), 1025)
        .await
        .expect_err("the session went on");

    assert_eq!(
        // The reason of the first invalid `length` field in the error's source chain.
        {
            let error: &dyn core::error::Error = &error;
            core::iter::successors(Some(error), |error| error.source())
                .filter_map(|error| error.downcast_ref::<DecodeError>())
                .find_map(|error| match error.kind() {
                    DecodeErrorKind::InvalidField {
                        field: "length",
                        reason,
                        ..
                    } => Some(*reason),
                    _ => None,
                })
        },
        Some(EXCEEDS_MAX_SIZE),
        "the session ended for another reason: {error:?}"
    );
}

// oracle: mutant the clipboard channel bounding its messages below the limit its backend asks for, or with none asked.
#[rstest]
#[case::at_the_limit(Some(1024), 1024)]
#[case::without_a_limit(None, u32::MAX)]
#[tokio::test]
async fn a_clipboard_message_within_the_backend_limit_keeps_the_session(
    #[case] limit: Option<usize>,
    #[case] declared: u32,
) {
    session_after_clipboard_message_start(limit, declared)
        .await
        .expect("the session ends when the client disconnects");
}
