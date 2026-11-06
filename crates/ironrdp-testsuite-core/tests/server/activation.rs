use core::time::Duration;
use std::io;
use std::sync::{Arc, Mutex};

use ironrdp_async::FramedWrite as _;
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::gcc::{
    ClientEarlyCapabilityFlags, ClientGccBlocks, ClientMessageChannelData, ClientMonitorData,
    ClientMonitorExtendedData, ClientNetworkData, ExtendedMonitorInfo, Monitor, MonitorFlags, MonitorOrientation,
};
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::mcs::{self, ConnectInitial};
use ironrdp_pdu::nego::{self, SecurityProtocol};
use ironrdp_pdu::rdp::capability_sets::CapabilitySet;
use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu};
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_server::{
    ConnectionHandler, ConnectionInfo, DesktopSize, DisplayContext, DisplayUpdate, KeyboardEvent, MouseEvent,
    RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerResult, TransportTls,
};
use ironrdp_testsuite_core::gcc::CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS;
use ironrdp_testsuite_core::rdp::{
    CLIENT_DEMAND_ACTIVE_PDU_BUFFER, CLIENT_FONT_LIST_BUFFER, CLIENT_INFO_PDU_BUFFER, CLIENT_SYNCHRONIZE_BUFFER,
    CONTROL_COOPERATE_BUFFER, CONTROL_REQUEST_CONTROL_BUFFER,
};
use ironrdp_tokio::TokioFramed;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio::sync::oneshot;

use super::acceptor::encode_send_data_request;

#[async_trait::async_trait]
trait ActivationFramed: Send {
    async fn read_frame(&mut self) -> io::Result<(ironrdp_pdu::Action, Vec<u8>)>;

    async fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()>;
}

#[async_trait::async_trait]
impl<S> ActivationFramed for TokioFramed<S>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    async fn read_frame(&mut self) -> io::Result<(ironrdp_pdu::Action, Vec<u8>)> {
        let (action, pdu) = TokioFramed::read_pdu(self).await?;
        Ok((action, pdu.to_vec()))
    }

    async fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()> {
        ironrdp_async::FramedWrite::write_all(self, bytes).await
    }
}

const CLIENT_SIZE: DesktopSize = DesktopSize {
    width: 1280,
    height: 720,
};

// oracle: mutant clients without desktop resize support never notify the display of their initial size
#[tokio::test]
async fn initial_size_is_requested_without_desktop_resize_support() {
    assert_eq!(activate(false, &[]).await.requests, vec![CLIENT_SIZE]);
}

// oracle: mutant absolute pointer input queued during activation uses the display's old size
#[tokio::test]
async fn input_backlog_observes_the_negotiated_display_size() {
    let input = FastPathInput::single(FastPathInputEvent::MouseEvent(MousePdu {
        flags: PointerFlags::MOVE,
        number_of_wheel_rotation_units: 0,
        x_position: 1234,
        y_position: 700,
    }));
    let state = activate(true, &encode_vec(&input).unwrap()).await;
    assert_eq!(state.pointers, vec![(1234, 700, CLIENT_SIZE)]);
}

#[tokio::test]
async fn client_monitors_ex_reaches_connection_info() {
    let monitors_ex = vec![
        ExtendedMonitorInfo {
            physical_width: 600,
            physical_height: 340,
            orientation: MonitorOrientation::Landscape,
            desktop_scale_factor: 150,
            device_scale_factor: 140,
        },
        ExtendedMonitorInfo {
            physical_width: 300,
            physical_height: 530,
            orientation: MonitorOrientation::Portrait,
            desktop_scale_factor: 100,
            device_scale_factor: 100,
        },
    ];
    let mut blocks = client_blocks(None);
    blocks.monitor = Some(ClientMonitorData {
        monitors: vec![
            Monitor {
                left: 0,
                top: 0,
                right: 639,
                bottom: 719,
                flags: MonitorFlags::PRIMARY,
            },
            Monitor {
                left: 640,
                top: 0,
                right: 1279,
                bottom: 719,
                flags: MonitorFlags::empty(),
            },
        ],
    });
    blocks.monitor_extended = Some(ClientMonitorExtendedData {
        extended_monitors_info: monitors_ex.clone(),
    });
    let state = Arc::new(Mutex::new(DisplayState {
        size: CLIENT_SIZE,
        requests: Vec::new(),
        pointers: Vec::new(),
    }));
    let recorded = Arc::new(Mutex::new(None));
    let (activated_tx, activated_rx) = oneshot::channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_input_handler(RecordingInput(Arc::clone(&state)))
        .with_display_handler(RecordingDisplay {
            state: Arc::clone(&state),
            activated: Some(activated_tx),
        })
        .with_honor_client_desktop_size(Some(CLIENT_SIZE))
        .with_connection_handler(Some(Box::new(MonitorsExRecorder(Arc::clone(&recorded)))))
        .build();
    let (client, server_side) = tokio::io::duplex(65536);
    let client = async {
        let mut framed = TokioFramed::new(client);
        play_client_with_blocks(&mut framed, blocks).await;
        activated_rx.await.expect("server entered the client loop");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_result, ()) = tokio::join!(
            Box::pin(server.run_connection_with(server_side, TransportTls::AlreadyDone)),
            client
        );
    })
    .await
    .expect("activation completed");

    // oracle: spec MS-RDPBCGR §2.2.1.3.9 (the Client Monitor Extended Data the client sent)
    assert_eq!(*recorded.lock().unwrap(), Some(monitors_ex));
}

/// Keeps the extended monitor data the connection info carried.
struct MonitorsExRecorder(Arc<Mutex<Option<Vec<ExtendedMonitorInfo>>>>);

impl ConnectionHandler for MonitorsExRecorder {
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        *self.0.lock().unwrap() = Some(info.client_monitors_ex.clone());
    }
}

#[derive(Debug)]
struct DisplayState {
    size: DesktopSize,
    requests: Vec<DesktopSize>,
    pointers: Vec<(u16, u16, DesktopSize)>,
}

struct RecordingDisplay {
    state: Arc<Mutex<DisplayState>>,
    activated: Option<oneshot::Sender<()>>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for RecordingDisplay {
    async fn size(&mut self) -> DesktopSize {
        self.state.lock().unwrap().size
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        let mut state = self.state.lock().unwrap();
        state.requests.push(client_size);
        state.size = client_size;
        state.size
    }

    async fn updates(&mut self, _ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.activated.take().unwrap().send(()).unwrap();
        Ok(Box::new(PendingUpdates))
    }
}

struct PendingUpdates;

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for PendingUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        core::future::pending().await
    }
}

struct RecordingInput(Arc<Mutex<DisplayState>>);

impl RdpServerInputHandler for RecordingInput {
    fn keyboard(&mut self, _event: KeyboardEvent) {}

    fn mouse(&mut self, event: MouseEvent) {
        if let MouseEvent::Move { x, y } = event {
            let mut state = self.0.lock().unwrap();
            let size = state.size;
            state.pointers.push((x, y, size));
        }
    }
}

async fn activate(desktop_resize_flag: bool, input: &[u8]) -> DisplayState {
    let state = Arc::new(Mutex::new(DisplayState {
        size: DesktopSize {
            width: 1920,
            height: 1080,
        },
        requests: Vec::new(),
        pointers: Vec::new(),
    }));
    let (activated_tx, activated_rx) = oneshot::channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_input_handler(RecordingInput(Arc::clone(&state)))
        .with_display_handler(RecordingDisplay {
            state: Arc::clone(&state),
            activated: Some(activated_tx),
        })
        .with_honor_client_desktop_size(Some(DesktopSize {
            width: 1920,
            height: 1080,
        }))
        .build();
    let (client, server_side) = tokio::io::duplex(65536);
    let client = async {
        let mut framed = TokioFramed::new(client);
        play_client(&mut framed, desktop_resize_flag, input).await;
        activated_rx.await.expect("server entered the client loop");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_result, ()) = tokio::join!(
            Box::pin(server.run_connection_with(server_side, TransportTls::AlreadyDone)),
            client
        );
    })
    .await
    .expect("activation completed");
    drop(server);
    Arc::try_unwrap(state).unwrap().into_inner().unwrap()
}

async fn play_client(framed: &mut TokioFramed<DuplexStream>, desktop_resize_flag: bool, input: &[u8]) {
    play_client_with_capabilities(framed, desktop_resize_flag, input, None).await;
}

pub(super) struct ClientActivation {
    pub(super) capabilities: Vec<CapabilitySet>,
    pub(super) user_channel_id: u16,
    pub(super) static_channel_ids: Vec<u16>,
    pub(super) message_channel_id: Option<u16>,
}

pub(super) async fn play_client_with_network<S>(
    framed: &mut TokioFramed<S>,
    desktop_resize_flag: bool,
    input: &[u8],
    remote_capabilities: Option<Vec<CapabilitySet>>,
    client_network_data: Option<ClientNetworkData>,
) -> ClientActivation
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    start_client_connection_request(framed).await;
    play_client_after_connection_request_with_blocks(
        framed,
        desktop_resize_flag,
        input,
        remote_capabilities,
        client_blocks(client_network_data),
    )
    .await
}

/// Like [`play_client_with_network`], for a client that joins the message channel and sets
/// RNS_UD_CS_SUPPORT_HEARTBEAT_PDU in its Client Core Data ([MS-RDPBCGR] 2.2.1.3.2), so the server may send it
/// Heartbeat PDUs.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub(super) async fn play_client_with_heartbeat_support<S>(framed: &mut TokioFramed<S>) -> ClientActivation
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    let mut blocks = client_blocks(None);
    blocks.message_channel = Some(ClientMessageChannelData);
    add_early_capability_flags(&mut blocks, ClientEarlyCapabilityFlags::SUPPORT_HEART_BEAT_PDU);
    play_client_with_blocks(framed, blocks).await
}

/// Like [`play_client_with_network`], for a client that sets RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL in its Client Core
/// Data, so the server offers it the graphics pipeline ([MS-RDPEGFX 1.5.1]).
///
/// [MS-RDPEGFX 1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f75a7d5c-141d-4bbc-8b27-3299378f8ac6
pub(super) async fn play_client_with_graphics_pipeline<S>(
    framed: &mut TokioFramed<S>,
    client_network_data: ClientNetworkData,
) -> ClientActivation
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    let mut blocks = client_blocks(Some(client_network_data));
    add_early_capability_flags(&mut blocks, ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL);
    play_client_with_blocks(framed, blocks).await
}

/// Plays a client that sends `blocks` as its GCC Conference Create Request, at [`CLIENT_SIZE`].
pub(super) async fn play_client_with_blocks<S>(framed: &mut TokioFramed<S>, blocks: ClientGccBlocks) -> ClientActivation
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    start_client_connection_request(framed).await;
    play_client_after_connection_request_with_blocks(framed, true, &[], None, blocks).await
}

/// The client's GCC blocks with no optional ones but `network`.
pub(super) fn client_blocks(network: Option<ClientNetworkData>) -> ClientGccBlocks {
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.network = network;
    blocks
}

/// Adds `flags` to the early capability flags of the client's Client Core Data.
fn add_early_capability_flags(blocks: &mut ClientGccBlocks, flags: ClientEarlyCapabilityFlags) {
    let early = &mut blocks.core.optional_data.early_capability_flags;
    *early = Some(early.unwrap_or_else(ClientEarlyCapabilityFlags::empty) | flags);
}

pub(super) async fn start_client_connection_request<S>(framed: &mut TokioFramed<S>)
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    let request = nego::ConnectionRequest {
        nego_data: None,
        flags: nego::RequestFlags::empty(),
        protocol: SecurityProtocol::empty(),
        correlation_info: None,
    };
    framed.write_all(&encode_vec(&X224(request)).unwrap()).await.unwrap();
    let _confirm = framed.read_pdu().await.unwrap();
}

pub(super) async fn play_client_after_connection_request<S>(
    framed: &mut TokioFramed<S>,
    desktop_resize_flag: bool,
    input: &[u8],
    remote_capabilities: Option<Vec<CapabilitySet>>,
) -> Vec<CapabilitySet>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    play_client_after_connection_request_with_blocks(
        framed,
        desktop_resize_flag,
        input,
        remote_capabilities,
        client_blocks(None),
    )
    .await
    .capabilities
}

async fn play_client_after_connection_request_with_blocks(
    framed: &mut dyn ActivationFramed,
    desktop_resize_flag: bool,
    input: &[u8],
    remote_capabilities: Option<Vec<CapabilitySet>>,
    mut blocks: ClientGccBlocks,
) -> ClientActivation {
    blocks.core.desktop_width = CLIENT_SIZE.width;
    blocks.core.desktop_height = CLIENT_SIZE.height;
    let mut initial = WriteBuf::new();
    ironrdp_connector::encode_x224_packet(&ConnectInitial::with_gcc_blocks(blocks).unwrap(), &mut initial).unwrap();
    framed.write_frame(initial.filled()).await.unwrap();
    let (_, response) = framed.read_frame().await.unwrap();
    let payload = decode::<X224<X224Data<'_>>>(&response).unwrap().0;
    let response = decode::<mcs::ConnectResponse>(payload.data.as_ref()).unwrap();
    let network = &response.conference_create_response.gcc_blocks().network;
    let io_channel_id = network.io_channel;
    let static_channel_ids = network.channel_ids.clone();
    let message_channel_id = response
        .conference_create_response
        .gcc_blocks()
        .message_channel
        .as_ref()
        .map(|data| data.mcs_message_channel_id);

    framed
        .write_frame(
            &encode_vec(&X224(mcs::ErectDomainPdu {
                sub_height: 0,
                sub_interval: 0,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    framed
        .write_frame(&encode_vec(&X224(mcs::AttachUserRequest)).unwrap())
        .await
        .unwrap();
    let (_, confirm) = framed.read_frame().await.unwrap();
    let user_channel_id = decode::<X224<mcs::AttachUserConfirm>>(&confirm).unwrap().0.initiator_id;
    for channel_id in [user_channel_id, io_channel_id]
        .into_iter()
        .chain(static_channel_ids.iter().copied())
        .chain(message_channel_id)
    {
        framed
            .write_frame(
                &encode_vec(&X224(mcs::ChannelJoinRequest {
                    initiator_id: user_channel_id,
                    channel_id,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let _confirm = framed.read_frame().await.unwrap();
    }
    let mut client_info = decode::<ironrdp_pdu::rdp::ClientInfoPdu>(&CLIENT_INFO_PDU_BUFFER).unwrap();
    if remote_capabilities.is_some() {
        client_info
            .client_info
            .flags
            .insert(ironrdp_pdu::rdp::client_info::ClientInfoFlags::RAIL);
    }
    framed
        .write_frame(&encode_send_data_request(
            user_channel_id,
            io_channel_id,
            &encode_vec(&client_info).unwrap(),
        ))
        .await
        .unwrap();
    let _license = framed.read_frame().await.unwrap();
    let (_, demand) = framed.read_frame().await.unwrap();
    let indication = mcs::decode_send_data_indication(&demand).unwrap();
    let demand = indication.decode_user_data::<ShareControlHeader>().unwrap();
    let ShareControlPdu::ServerDemandActive(demand) = demand.share_control_pdu else {
        panic!("expected Demand Active");
    };
    let bitmap = demand
        .pdu
        .capability_sets
        .iter()
        .find_map(|capability| match capability {
            CapabilitySet::Bitmap(bitmap) => Some(bitmap),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (bitmap.desktop_width, bitmap.desktop_height),
        (CLIENT_SIZE.width, CLIENT_SIZE.height)
    );

    confirm_activation(
        framed,
        desktop_resize_flag,
        input,
        remote_capabilities,
        (user_channel_id, io_channel_id),
        CLIENT_SIZE,
    )
    .await;
    // oracle: spec MS-RDPBCGR §3.3.5.10.1 (the server notifies the client once the user has logged on, which these
    // servers take to be at activation)
    let (_, logon) = framed.read_frame().await.unwrap();
    let logon = mcs::decode_send_data_indication(&logon)
        .unwrap()
        .decode_user_data::<ShareControlHeader>()
        .unwrap();
    assert!(
        matches!(
            logon.share_control_pdu,
            ShareControlPdu::Data(ShareDataHeader {
                share_data_pdu: ShareDataPdu::SaveSessionInfo(_),
                ..
            })
        ),
        "expected the logon notification"
    );
    ClientActivation {
        capabilities: demand.pdu.capability_sets,
        user_channel_id,
        static_channel_ids,
        message_channel_id,
    }
}

pub(super) async fn play_client_with_capabilities<S>(
    framed: &mut TokioFramed<S>,
    desktop_resize_flag: bool,
    input: &[u8],
    remote_capabilities: Option<Vec<CapabilitySet>>,
) -> Vec<CapabilitySet>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    play_client_with_network(framed, desktop_resize_flag, input, remote_capabilities, None)
        .await
        .capabilities
}

pub(super) async fn reactivate_client_with_capabilities(
    framed: &mut TokioFramed<DuplexStream>,
    desktop_size: DesktopSize,
    remote_capabilities: Vec<CapabilitySet>,
) -> Vec<CapabilitySet> {
    let (_, demand) = framed.read_pdu().await.unwrap();
    let indication = mcs::decode_send_data_indication(&demand).unwrap();
    let header = indication.decode_user_data::<ShareControlHeader>().unwrap();
    let ShareControlPdu::ServerDemandActive(demand) = header.share_control_pdu else {
        panic!("expected Demand Active");
    };
    confirm_activation(
        framed,
        true,
        &[],
        Some(remote_capabilities),
        (indication.initiator_id, indication.channel_id),
        desktop_size,
    )
    .await;
    demand.pdu.capability_sets
}

async fn confirm_activation(
    framed: &mut dyn ActivationFramed,
    desktop_resize_flag: bool,
    input: &[u8],
    remote_capabilities: Option<Vec<CapabilitySet>>,
    (user_channel_id, io_channel_id): (u16, u16),
    desktop_size: DesktopSize,
) {
    let mut confirm = decode::<ShareControlHeader>(&CLIENT_DEMAND_ACTIVE_PDU_BUFFER).unwrap();
    let ShareControlPdu::ClientConfirmActive(active) = &mut confirm.share_control_pdu else {
        panic!("expected Confirm Active fixture");
    };
    for capability in &mut active.pdu.capability_sets {
        if let CapabilitySet::Bitmap(bitmap) = capability {
            bitmap.desktop_width = desktop_size.width;
            bitmap.desktop_height = desktop_size.height;
            bitmap.desktop_resize_flag = desktop_resize_flag;
        }
    }
    if let Some(capabilities) = remote_capabilities {
        active.pdu.capability_sets.retain(|capability| {
            !matches!(
                capability,
                CapabilitySet::MultiFragmentUpdate(_)
                    | CapabilitySet::BitmapCodecs(_)
                    | CapabilitySet::SurfaceCommands(_)
            )
        });
        active.pdu.capability_sets.extend(capabilities);
    }
    framed
        .write_frame(&encode_send_data_request(
            user_channel_id,
            io_channel_id,
            &encode_vec(&confirm).unwrap(),
        ))
        .await
        .unwrap();
    for pdu in [
        &CLIENT_SYNCHRONIZE_BUFFER[..],
        &CONTROL_COOPERATE_BUFFER[..],
        &CONTROL_REQUEST_CONTROL_BUFFER[..],
    ] {
        framed
            .write_frame(&encode_send_data_request(user_channel_id, io_channel_id, pdu))
            .await
            .unwrap();
    }
    framed.write_frame(input).await.unwrap();
    framed
        .write_frame(&encode_send_data_request(
            user_channel_id,
            io_channel_id,
            &CLIENT_FONT_LIST_BUFFER,
        ))
        .await
        .unwrap();
    for _ in 0..4 {
        let _response = framed.read_frame().await.unwrap();
    }
}
