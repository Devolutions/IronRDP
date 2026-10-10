use std::borrow::Cow;
use std::sync::Arc;

use ironrdp_bulk::{BulkCompressor, CompressionType as BulkCompressionType};
use ironrdp_core::{MonotonicInstant, ReadCursor, WriteBuf, decode, decode_cursor, encode_vec};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlMonitorLayout};
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessageBatch, DynamicChannelMut, DynamicChannelRef};
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::compositor::WindowUpdate;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader};
use ironrdp_pdu::gcc::{ChannelName, Monitor};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle, Rectangle as _};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, FastPathInputHeader};
use ironrdp_pdu::pointer::PointerUpdateData;
use ironrdp_pdu::rdp::autodetect::AutoDetectRequest;
use ironrdp_pdu::rdp::capability_sets::WindowSupportLevel;
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::headers::{BASIC_SECURITY_HEADER_SIZE, ShareDataPdu};
use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu};
use ironrdp_pdu::rdp::refresh_rectangle::RefreshRectanglePdu;
use ironrdp_pdu::rdp::server_error_info::ErrorInfo;
use ironrdp_pdu::rdp::server_notifications::{KeyboardIndicators, PlaySoundPdu, SetKeyboardImeStatusPdu, StatusCode};
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::rdp::session_info::{LogonErrorsInfo, ServerAutoReconnect};
use ironrdp_pdu::rdp::suppress_output::SuppressOutputPdu;
use ironrdp_pdu::slow_path::{self, GraphicsUpdateType};
use ironrdp_pdu::window::{
    WindowingOrder, WindowingOrdersUpdate, try_decode_fast_path_windowing_orders, try_decode_slow_path_windowing_orders,
};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{Action, mcs};
use ironrdp_rdpei::RdpeiClient;
use ironrdp_rdpsec::{SEC_AUTODETECT_RSP, SEC_ENCRYPT, SEC_SECURE_CHECKSUM, SEC_TRANSPORT_RSP, SharedSecurity};
use ironrdp_svc::{StaticChannelSet, SvcMessage, SvcProcessor, SvcProcessorMessages};
use tracing::{debug, trace, warn};

use crate::fast_path::UpdateKind;
use crate::image::DecodedImage;
use crate::{SessionError, SessionErrorExt as _, SessionResult, fast_path, reason_err, x224};

fn to_bulk_compression_type(compression_type: CompressionType) -> BulkCompressionType {
    match compression_type {
        CompressionType::K8 => BulkCompressionType::Rdp4,
        CompressionType::K64 => BulkCompressionType::Rdp5,
        CompressionType::Rdp6 => BulkCompressionType::Rdp6,
        CompressionType::Rdp61 => BulkCompressionType::Rdp61,
    }
}

pub struct ActiveStage {
    x224_processor: x224::Processor,
    fast_path_processor: fast_path::Processor,
    /// Shared server-to-client compression history across all output transports.
    bulk_decompressor: Option<BulkCompressor>,
    enable_server_pointer: bool,
    window_support_level: Option<WindowSupportLevel>,
    graphics_output_needs_full_refresh: bool,
    graphics_output_reset: Option<(u16, u16)>,
    server_error_info: Option<ErrorInfo>,
    damage_regions: Vec<InclusiveRectangle>,
    io_channel_id: u16,
    message_channel_id: Option<u16>,
    /// Standard RDP Security cryptor shared with the connector; `None` when
    /// the session was negotiated over TLS/CredSSP (or plaintext).
    security: Option<SharedSecurity>,
}

/// Builder for [`ActiveStage`].
///
/// All fields are required; they are typically taken straight from `ironrdp-connector`’s
/// `ConnectionResult` once the connection sequence is finalized.
pub struct ActiveStageBuilder {
    pub static_channels: StaticChannelSet,
    pub user_channel_id: u16,
    pub io_channel_id: u16,
    pub message_channel_id: Option<u16>,
    pub share_id: u32,
    /// The bulk compression type negotiated during connection activation.
    pub compression_type: Option<CompressionType>,
    /// Enable server-side pointer updates (client-side pointer rendering).
    pub enable_server_pointer: bool,
    /// Use software rendering mode for pointer bitmap generation.
    pub pointer_software_rendering: bool,
    /// Standard RDP Security cryptor handed over by the connector
    /// (`ConnectionResult::security`); `None` when not negotiated.
    pub security: Option<SharedSecurity>,
}

impl ActiveStageBuilder {
    pub fn build(self) -> ActiveStage {
        let Self {
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            share_id,
            compression_type,
            enable_server_pointer,
            pointer_software_rendering,
            security,
        } = self;

        let x224_processor = x224::Processor::new(
            static_channels,
            user_channel_id,
            io_channel_id,
            message_channel_id,
            share_id,
        );

        let fast_path_processor = fast_path::ProcessorBuilder {
            io_channel_id,
            user_channel_id,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
        }
        .build();

        ActiveStage {
            x224_processor,
            fast_path_processor,
            bulk_decompressor: new_bulk_decompressor(compression_type),
            enable_server_pointer,
            window_support_level: None,
            graphics_output_needs_full_refresh: false,
            graphics_output_reset: None,
            server_error_info: None,
            damage_regions: Vec::new(),
            io_channel_id,
            message_channel_id,
            security,
        }
    }
}

fn new_bulk_decompressor(compression_type: Option<CompressionType>) -> Option<BulkCompressor> {
    compression_type.map(|compression_type| BulkCompressor::new(to_bulk_compression_type(compression_type)))
}

/// Encodes `events` into Fast-Path Input PDUs ([\[MS-RDPBCGR\] 2.2.8.1.2]), one PDU per
/// [`FastPathInput::MAX_EVENTS`] events, in order.
///
/// It reads no session state, so a client can call it while another thread drives
/// [`ActiveStage::process`]. It does not redraw the client-side software pointer:
/// [`ActiveStage::process_fastpath_input`] does that on top of these frames.
///
/// [\[MS-RDPBCGR\] 2.2.8.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b8e7c588-51cb-455b-bb73-92d480903133
pub fn encode_fastpath_input(events: &[FastPathInputEvent]) -> SessionResult<Vec<Vec<u8>>> {
    events
        .chunks(FastPathInput::MAX_EVENTS)
        .map(|event_chunk| {
            // PERF: unnecessary copy
            let fastpath_input = FastPathInput::new(event_chunk.to_vec()).map_err(SessionError::decode)?;
            encode_vec(&fastpath_input).map_err(SessionError::encode)
        })
        .collect()
}

impl ActiveStage {
    pub fn update_mouse_pos(&mut self, x: u16, y: u16) {
        self.fast_path_processor.update_mouse_pos(x, y);
    }

    /// Returns whether a malformed Fast-Path bitmap was discarded and needs a full visual recovery.
    ///
    /// The caller decides whether the negotiated capabilities permit a recovery request.
    pub fn take_bitmap_recovery_request(&mut self) -> bool {
        self.fast_path_processor.take_bitmap_recovery_request()
    }

    /// Takes the exact framebuffer regions changed by the most recent processing call.
    pub fn take_damage_regions(&mut self) -> Vec<InclusiveRectangle> {
        core::mem::take(&mut self.damage_regions)
    }

    /// Takes the latest server `errorInfo` received by this stage, leaving subsequent calls empty until another arrives.
    ///
    /// The corresponding output remains [`ActiveStageOutput::Terminate`] with [`GracefulDisconnectReason::Other`].
    /// The code comes from [MS-RDPBCGR] section 2.2.5.1.1, "Set Error Info PDU Data (TS_SET_ERROR_INFO_PDU)".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/openspecs/windows_protocols/ms-rdpbcgr/a21a1bd9-2303-49c1-90ec-3932435c248c
    pub fn take_server_error_info(&mut self) -> Option<ErrorInfo> {
        self.server_error_info.take()
    }

    /// Encodes outgoing input events and modifies image if necessary (e.g for client-side pointer
    /// rendering).
    ///
    /// Without software pointer rendering, the frames are exactly those of
    /// [`encode_fastpath_input`], which needs neither the stage nor the image.
    pub fn process_fastpath_input(
        &mut self,
        image: &mut DecodedImage,
        events: &[FastPathInputEvent],
    ) -> SessionResult<Vec<ActiveStageOutput>> {
        self.damage_regions.clear();
        if events.is_empty() {
            return Ok(Vec::new());
        }

        // Mouse move events are prevalent, so we can preallocate space for
        // response frames + graphics update.
        let mut output = Vec::with_capacity(events.len().div_ceil(FastPathInput::MAX_EVENTS) + 1);
        for frame in encode_fastpath_input(events)? {
            output.push(ActiveStageOutput::ResponseFrame(self.secure_outgoing_frame(frame)?));
        }
        output.extend(self.move_software_pointer(image, events)?);

        Ok(output)
    }

    /// Modifies image for input events sent on another channel, such as the MS-RDPECI core input
    /// dynamic channel, the way [`Self::process_fastpath_input`] does without encoding the events.
    pub fn process_input_pointer(
        &mut self,
        image: &mut DecodedImage,
        events: &[FastPathInputEvent],
    ) -> SessionResult<Option<ActiveStageOutput>> {
        self.damage_regions.clear();
        self.move_software_pointer(image, events)
    }

    fn move_software_pointer(
        &mut self,
        image: &mut DecodedImage,
        events: &[FastPathInputEvent],
    ) -> SessionResult<Option<ActiveStageOutput>> {
        // If pointer rendering is disabled - we can skip the rest
        if !self.enable_server_pointer {
            return Ok(None);
        }

        // If mouse was moved by client - we should update framebuffer to reflect new
        // pointer position
        let mouse_pos = events.iter().rev().find_map(|event| match event {
            FastPathInputEvent::MouseEvent(event) => Some((event.x_position, event.y_position)),
            FastPathInputEvent::MouseEventEx(event) => Some((event.x_position, event.y_position)),
            _ => None,
        });

        let Some((mouse_x, mouse_y)) = mouse_pos else {
            return Ok(None);
        };

        // Graphics update is only sent when update is visually changed the framebuffer
        let Some(rect) = image.move_pointer(mouse_x, mouse_y)? else {
            return Ok(None);
        };
        self.damage_regions.push(rect.clone());
        Ok(Some(ActiveStageOutput::GraphicsUpdate(rect)))
    }

    /// Process a frame received from the server.
    ///
    /// `received_at` is when the transport read the frame, such as `Framed::last_read_at()`
    /// from `ironrdp-async` or `ironrdp-blocking`. Use one monotonic clock for every frame, and
    /// keep the read time for buffered frames so bandwidth measurements reflect network arrival.
    /// With `None`, a Bandwidth Measure Stop is answered with `timeDelta = 1` and
    /// `byteCount = 0`, which the server reads as 0 kbps ([\[MS-RDPBCGR\] 3.3.5.14]).
    ///
    /// [\[MS-RDPBCGR\] 3.3.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b716fd9a-5a0b-4970-b5d0-f1be451408b7
    pub fn process(
        &mut self,
        image: &mut DecodedImage,
        action: Action,
        frame: &[u8],
        received_at: Option<MonotonicInstant>,
    ) -> SessionResult<Vec<ActiveStageOutput>> {
        self.damage_regions.clear();
        let (mut stage_outputs, processor_updates) = match action {
            Action::FastPath => {
                let frame = self.decrypt_fast_path_frame(frame)?;
                self.x224_processor.record_bandwidth_bytes(frame.len());
                let mut output = WriteBuf::new();
                let processor_updates =
                    self.fast_path_processor
                        .process(image, &frame, &mut output, &mut self.bulk_decompressor)?;
                (
                    vec![ActiveStageOutput::ResponseFrame(output.into_inner())],
                    processor_updates,
                )
            }
            Action::X224 => {
                let frame = self.decrypt_x224_frame(frame)?;
                let x224_outputs = self
                    .x224_processor
                    .process(&frame, &mut self.bulk_decompressor, received_at)?;
                let mut stage_outputs = Vec::new();
                let mut processor_updates = Vec::new();

                for output in x224_outputs {
                    match output {
                        x224::ProcessorOutput::GraphicsUpdate(data) => {
                            let (updates, windowing_orders) = process_slow_path_graphics(
                                &mut self.fast_path_processor,
                                image,
                                self.window_support_level,
                                &data,
                            )?;
                            processor_updates.extend(updates);
                            if let Some(windowing_orders) = windowing_orders {
                                stage_outputs.push(ActiveStageOutput::WindowingOrders(windowing_orders));
                            }
                        }
                        x224::ProcessorOutput::PointerUpdate(data) => {
                            let updates = process_slow_path_pointer(&mut self.fast_path_processor, image, &data)?;
                            processor_updates.extend(updates);
                        }
                        other => {
                            if let x224::ProcessorOutput::Disconnect(x224::DisconnectDescription::ErrorInfo(info)) =
                                &other
                            {
                                self.server_error_info = Some(*info);
                            }
                            stage_outputs.push(ActiveStageOutput::try_from(other)?);
                        }
                    }
                }

                // EGFX data only ever arrives over a DVC, which is X224-carried (or carried by a
                // Soft-Sync tunnel, see `process_dvc_tunnel`), so the compositor is drained here
                // rather than in the Action::FastPath arm, which runs on every fast-path frame
                // (the highest-frequency path in a session).
                let (region, window_updates) = self.drain_graphics_pipeline(image)?;
                if let Some(region) = region {
                    stage_outputs.push(ActiveStageOutput::GraphicsUpdate(region));
                }
                if !window_updates.is_empty() {
                    stage_outputs.push(ActiveStageOutput::WindowSurfaceUpdates(window_updates));
                }

                (stage_outputs, processor_updates)
            }
        };

        self.push_processor_updates(image, processor_updates, &mut stage_outputs)?;

        for stage_output in &mut stage_outputs {
            if let ActiveStageOutput::ResponseFrame(frame) = stage_output {
                *frame = self.secure_outgoing_frame(core::mem::take(frame))?;
            }
        }

        Ok(stage_outputs)
    }

    /// Applies a pointer update that arrived outside the fast-path and slow-path output, such as
    /// one from the [MS-RDPEMSC] mouse cursor channel.
    ///
    /// The update goes through the same pointer cache, server-pointer setting and software
    /// rendering as [MS-RDPBCGR] pointer updates.
    /// Damage regions add to those of the last call to [`ActiveStage::process`] or
    /// [`ActiveStage::process_dvc_tunnel`].
    ///
    /// [MS-RDPEMSC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemsc/
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    pub fn process_pointer_update(
        &mut self,
        image: &mut DecodedImage,
        update: PointerUpdateData<'_>,
    ) -> SessionResult<Vec<ActiveStageOutput>> {
        let processor_updates = self.fast_path_processor.process_pointer_update(image, update)?;
        let mut stage_outputs = Vec::new();
        self.push_processor_updates(image, processor_updates, &mut stage_outputs)?;
        Ok(stage_outputs)
    }

    /// Turns processor updates into outputs, then widens the first graphics update after a
    /// graphics reset.
    ///
    /// UNTESTED: through `process_pointer_update`, a software-rendered pointer can be the first
    /// graphics update after a reset, and is widened like any other.
    fn push_processor_updates(
        &mut self,
        image: &DecodedImage,
        processor_updates: Vec<UpdateKind>,
        stage_outputs: &mut Vec<ActiveStageOutput>,
    ) -> SessionResult<()> {
        let rendered_windowing_orders = self.fast_path_processor.take_windowing_orders();
        if !rendered_windowing_orders.is_empty() {
            if let Some(windowing_orders) =
                forward_windowing_orders(self.window_support_level, rendered_windowing_orders)?
            {
                stage_outputs.push(ActiveStageOutput::WindowingOrders(windowing_orders));
            }
        }
        for update in processor_updates {
            match update {
                UpdateKind::None => {}
                UpdateKind::Orders(data) => {
                    if let Some(windowing_orders) =
                        process_fast_path_windowing_orders(self.window_support_level, &data)?
                    {
                        stage_outputs.push(ActiveStageOutput::WindowingOrders(windowing_orders));
                    }
                }
                UpdateKind::Region(region) => {
                    self.damage_regions.push(region.clone());
                    stage_outputs.push(ActiveStageOutput::GraphicsUpdate(region));
                }
                UpdateKind::PointerDefault => {
                    stage_outputs.push(ActiveStageOutput::PointerDefault);
                }
                UpdateKind::PointerHidden => {
                    stage_outputs.push(ActiveStageOutput::PointerHidden);
                }
                UpdateKind::PointerPosition { x, y } => {
                    stage_outputs.push(ActiveStageOutput::PointerPosition { x, y });
                }
                UpdateKind::PointerBitmap(pointer) => {
                    stage_outputs.push(ActiveStageOutput::PointerBitmap(pointer));
                }
            }
        }
        self.widen_to_full_refresh(image, stage_outputs);

        Ok(())
    }

    /// Drains the client-side EGFX compositor: follows a pending `ResetGraphics`, composites
    /// each completed-frame output region into `image` and records its damage.
    ///
    /// Returns the union of the changed output regions, or `None` when nothing was pending,
    /// and the RemoteApp window regions, which are not part of `image`.
    fn drain_graphics_pipeline(
        &mut self,
        image: &mut DecodedImage,
    ) -> SessionResult<(Option<InclusiveRectangle>, Vec<WindowUpdate>)> {
        let Some(composited) = self
            .get_dvc_mut::<GraphicsPipelineClient>()
            .map(|mut gfx| composite_graphics_pipeline(gfx.processor_mut(), image))
            .transpose()?
        else {
            return Ok((None, Vec::new()));
        };
        if composited.reset {
            self.graphics_output_needs_full_refresh = true;
            self.graphics_output_reset = Some((image.width(), image.height()));
        }
        self.damage_regions.extend(composited.regions);
        Ok((composited.region, composited.window_updates))
    }

    /// Takes the latest accepted graphics-output reset, even before its first frame arrives.
    ///
    /// A Display Control resize completes through this reset instead of reactivation when
    /// graphics use the pipeline, per [MS-RDPEDISP] section 1.3, "Protocol Overview (Synopsis)".
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
    pub fn take_graphics_output_reset(&mut self) -> Option<(u16, u16)> {
        self.graphics_output_reset.take()
    }

    /// Composites RGBA pixels rendered outside the session, such as client-side video, into
    /// `image` and records their damage like a graphics pipeline update.
    ///
    /// Each update is a region with exclusive right and bottom edges and its tightly packed RGBA
    /// rows. Updates outside the image are dropped. Returns the union of the changed regions.
    pub fn composite_rgba32(
        &mut self,
        image: &mut DecodedImage,
        updates: impl IntoIterator<Item = (ExclusiveRectangle, Vec<u8>)>,
    ) -> SessionResult<Option<InclusiveRectangle>> {
        let (region, damage_regions) = composite_graphics_updates(image, updates)?;
        self.damage_regions.extend(damage_regions);
        Ok(region)
    }

    /// After a graphics output reset, widens the first graphics update to the whole image so
    /// the caller repaints everything the reset cleared.
    fn widen_to_full_refresh(&mut self, image: &DecodedImage, stage_outputs: &mut [ActiveStageOutput]) {
        if self.graphics_output_needs_full_refresh
            && let Some(ActiveStageOutput::GraphicsUpdate(region)) = stage_outputs
                .iter_mut()
                .find(|output| matches!(output, ActiveStageOutput::GraphicsUpdate(_)))
        {
            *region = InclusiveRectangle {
                left: 0,
                top: 0,
                right: image.width().saturating_sub(1),
                bottom: image.height().saturating_sub(1),
            };
            self.damage_regions.clear();
            self.damage_regions.push(region.clone());
            self.graphics_output_needs_full_refresh = false;
        }
    }

    //== Standard RDP Security (MS-RDPBCGR 5.3) ==//
    //
    // The cryptor (`SharedSecurity`) is created by the connector during the
    // Secure Settings Exchange and handed over through `ConnectionResult`;
    // from that point every byte on the wire (both directions) travels inside
    // the `[flags u16][pad u16][MAC 8B][RC4 cipher]` envelope. `decrypt_checked`
    // resynchronises the RC4 keystream via a MAC-guided scan, mirroring the
    // server's per-PDU keystream consumption.

    /// Decrypts an inbound fast-path frame. Unlike the slow-path envelope,
    /// the server does not prepend a 12-byte security header: the MAC sits
    /// directly after the fast-path header's length field, ahead of the
    /// RC4-encrypted update data (`[fpHdr][len][MAC 8B][cipher]`). The frame
    /// is rebuilt around the recovered update data with the ENCRYPTED bit
    /// cleared. No-op when the cryptor is unarmed or the bit is not set.
    fn decrypt_fast_path_frame<'a>(&self, frame: &'a [u8]) -> SessionResult<Cow<'a, [u8]>> {
        let Some(security) = &self.security else {
            return Ok(Cow::Borrowed(frame));
        };

        let mut cursor = ReadCursor::new(frame);
        let header = decode_cursor::<FastPathHeader>(&mut cursor).map_err(SessionError::decode)?;
        if !header.flags.contains(EncryptionFlags::ENCRYPTED) {
            return Ok(Cow::Borrowed(frame));
        }

        let body_offset = frame.len().saturating_sub(header.data_length);
        let Some(body) = frame.get(body_offset..) else {
            return Err(reason_err!(
                "fast path",
                "encrypted fast-path frame has an inconsistent length"
            ));
        };
        if body.len() < 8 {
            return Err(reason_err!(
                "fast path",
                "encrypted fast-path PDU is too short for a MAC"
            ));
        }

        let plaintext = security.lock().unwrap().decrypt_checked(&body[8..], &body[0..8]);

        let header = FastPathHeader::new(header.flags & !EncryptionFlags::ENCRYPTED, plaintext.len());
        let mut rebuilt = encode_vec(&header).map_err(SessionError::encode)?;
        rebuilt.extend_from_slice(&plaintext);

        Ok(Cow::Owned(rebuilt))
    }

    /// Decrypts an inbound slow-path frame: an MCS Send Data Indication whose
    /// user data starts with the `SEC_ENCRYPT` envelope. The frame is
    /// re-encoded around the recovered payload so the X.224 demux sees the
    /// plaintext shape. Frames without the envelope pass through untouched
    /// (this includes the plaintext license PDU quirk, whose embedded
    /// BasicSecurityHeader is consumed downstream).
    fn decrypt_x224_frame<'a>(&self, frame: &'a [u8]) -> SessionResult<Cow<'a, [u8]>> {
        let Some(security) = &self.security else {
            return Ok(Cow::Borrowed(frame));
        };

        let pdu = match decode::<X224<mcs::McsMessage<'_>>>(frame) {
            Ok(pdu) => pdu,
            Err(_) => return Ok(Cow::Borrowed(frame)),
        };

        let mcs::McsMessage::SendDataIndication(data) = pdu.0 else {
            return Ok(Cow::Borrowed(frame));
        };

        if data.user_data.len() < 4 {
            return Ok(Cow::Borrowed(frame));
        }
        let flags = u16::from_le_bytes([data.user_data[0], data.user_data[1]]);
        if flags & SEC_ENCRYPT == 0 {
            return Ok(Cow::Borrowed(frame));
        }
        if data.user_data.len() < 12 {
            return Err(reason_err!("x224", "encrypted slow-path PDU is too short for a MAC"));
        }

        let plaintext = security
            .lock()
            .unwrap()
            .decrypt_checked(&data.user_data[12..], &data.user_data[4..12]);

        let plaintext = if Some(data.channel_id) == self.message_channel_id {
            let type_flags = flags & !(SEC_ENCRYPT | SEC_SECURE_CHECKSUM);
            let mut framed = Vec::with_capacity(BASIC_SECURITY_HEADER_SIZE + plaintext.len());
            framed.extend_from_slice(&type_flags.to_le_bytes());
            framed.extend_from_slice(&0u16.to_le_bytes());
            framed.extend_from_slice(&plaintext);
            framed
        } else {
            plaintext
        };

        let secured = mcs::McsMessage::SendDataIndication(mcs::SendDataIndication {
            initiator_id: data.initiator_id,
            channel_id: data.channel_id,
            user_data: Cow::Owned(plaintext),
        });
        let rebuilt = encode_vec(&X224(secured)).map_err(SessionError::encode)?;

        Ok(Cow::Owned(rebuilt))
    }

    /// Decrypts an inbound raw frame for out-of-band consumption, e.g. when the
    /// caller drives a Deactivation-Reactivation Sequence directly and steps the
    /// activation sequence itself. Keeping this in one place matters for
    /// standard RDP security: every received frame must advance the receive
    /// cipher stream — including fast-path updates the caller may discard — or
    /// all later decryptions desync into garbage.
    pub fn decrypt_inbound_frame<'a>(&self, action: Action, frame: &'a [u8]) -> SessionResult<Cow<'a, [u8]>> {
        match action {
            Action::FastPath => self.decrypt_fast_path_frame(frame),
            Action::X224 => self.decrypt_x224_frame(frame),
        }
    }

    /// Secures an outgoing plaintext frame produced by this stage: slow-path
    /// frames (leading TPKT byte) get their MCS user data enveloped per the
    /// channel MAC rules, fast-path input frames get an 8-byte MAC
    /// ahead of the RC4-encrypted events. No-op when the
    /// cryptor is unarmed.
    ///
    /// Public so callers that step a reactivation sequence themselves (and
    /// therefore bypass [`Self::process`]) can still envelope their output;
    /// sending those PDUs unencrypted makes the server drop the connection.
    pub fn secure_outgoing_frame(&self, frame: Vec<u8>) -> SessionResult<Vec<u8>> {
        let Some(security) = &self.security else {
            return Ok(frame);
        };

        // The processor emits an empty response buffer for frames that need no
        // reply; there is nothing to envelope and writing it is a no-op.
        if frame.is_empty() {
            return Ok(frame);
        }

        if frame.first() == Some(&0x03) {
            self.secure_slow_path_frame(security, frame)
        } else {
            self.secure_fast_path_frame(security, frame)
        }
    }

    /// Envelopes the MCS user data of an outgoing slow-path frame.
    ///
    /// The MAC variant follows the channel rules observed on the wire with
    /// Windows servers: I/O-channel uplinks always carry the plain MAC, the
    /// message channel always uses the SECURE_CHECKSUM counter MAC, and the
    /// remaining static channels switch to the counter MAC once that variant
    /// is armed (Demand Active extraFlags 0x10). Message-channel PDUs that
    /// embed their own 4-byte BasicSecurityHeader (autodetect and
    /// multitransport responses) dissolve it into the envelope: the type bits
    /// travel in the envelope flags and the 4 bytes are struck from the body.
    fn secure_slow_path_frame(&self, security: &SharedSecurity, frame: Vec<u8>) -> SessionResult<Vec<u8>> {
        // A multi-chunk SVC payload (e.g. a Format Data Response split at the
        // negotiated channel chunk size) arrives here as a concatenation of
        // complete TPKT/X.224/MCS SendDataRequest PDUs. Each must be enveloped
        // on its own: dropping the trailing PDUs would leave the peer's
        // reassembly waiting forever, while enveloping the concatenation as a
        // single PDU would corrupt the crypto state.
        let mut secured = Vec::with_capacity(frame.len() + 64);
        let mut cursor = ReadCursor::new(&frame);
        while !cursor.is_empty() {
            let pdu = decode_cursor::<X224<mcs::McsMessage<'_>>>(&mut cursor).map_err(SessionError::decode)?;
            let mcs::McsMessage::SendDataRequest(req) = pdu.0 else {
                return Err(reason_err!(
                    "x224",
                    "outgoing frame is not an MCS Send Data Request (this is a bug)"
                ));
            };

            let mut flags = 0u16;
            let mut body = req.user_data.as_ref();
            let use_counter = if req.channel_id == self.io_channel_id {
                false
            } else if Some(req.channel_id) == self.message_channel_id {
                if body.len() >= BASIC_SECURITY_HEADER_SIZE {
                    let embedded = u16::from_le_bytes([body[0], body[1]]);
                    if embedded == SEC_AUTODETECT_RSP || embedded == SEC_TRANSPORT_RSP {
                        flags |= embedded;
                        body = &body[BASIC_SECURITY_HEADER_SIZE..];
                    }
                }
                true
            } else {
                security.lock().unwrap().secure_checksum
            };
            if use_counter {
                flags |= SEC_SECURE_CHECKSUM;
            }

            let envelope = security.lock().unwrap().encrypt_envelope(flags, body, use_counter);

            let single = mcs::SendDataRequest {
                initiator_id: req.initiator_id,
                channel_id: req.channel_id,
                user_data: Cow::Owned(envelope),
            };
            secured.extend_from_slice(&encode_vec(&X224(single)).map_err(SessionError::encode)?);
        }

        Ok(secured)
    }

    /// Envelopes the events of an outgoing fast-path input frame. Fast-path
    /// input travels on the I/O channel, so it always carries the plain MAC.
    ///
    /// Unlike the slow-path envelope ([flags u16][pad u16][MAC][cipher]), a
    /// fast-path input frame carries no security header: the 8-byte MAC sits
    /// directly after the fast-path header's length field ([MS-RDPBCGR 5.3.2]).
    /// `encrypt_envelope` emits the slow-path preamble, so build the envelope
    /// from the MAC and the RC4 keystream directly.
    fn secure_fast_path_frame(&self, security: &SharedSecurity, frame: Vec<u8>) -> SessionResult<Vec<u8>> {
        let mut cursor = ReadCursor::new(&frame);
        let header = decode_cursor::<FastPathInputHeader>(&mut cursor).map_err(SessionError::decode)?;
        let events_offset = frame.len().saturating_sub(header.data_length);

        let (mac, body) = {
            let mut security = security.lock().unwrap();
            let mac = security.mac(&frame[events_offset..], None);
            let body = security.encrypt(&frame[events_offset..]);
            (mac, body)
        };

        let secured_header = FastPathInputHeader {
            flags: EncryptionFlags::ENCRYPTED,
            data_length: mac.len() + body.len(),
            num_events: header.num_events,
        };
        let mut secured = encode_vec(&secured_header).map_err(SessionError::encode)?;
        secured.extend_from_slice(&mac);
        secured.extend_from_slice(&body);

        Ok(secured)
    }

    /// Replaces the fast-path processor wholesale.
    ///
    /// Prefer [`ActiveStage::reactivate`] for a Deactivation-Reactivation Sequence: it also
    /// updates the share_id and the server-pointer setting, which a bare replacement does not.
    pub fn set_fastpath_processor(&mut self, processor: fast_path::Processor) {
        self.fast_path_processor = processor;
    }

    /// Updates the share_id used by the x224 processor for encoding ShareDataPdu.
    ///
    /// [`ActiveStage::reactivate`] already does this, so a Deactivation-Reactivation Sequence does
    /// not need to call it.
    pub fn set_share_id(&mut self, share_id: u32) {
        self.x224_processor.set_share_id(share_id);
    }

    /// Updates the negotiated maximum payload length of outgoing static virtual channel chunks.
    pub fn set_static_channel_chunk_size(&mut self, maximum_chunk_size: usize) -> bool {
        self.x224_processor.set_static_channel_chunk_size(maximum_chunk_size)
    }

    /// Returns the negotiated maximum payload length of outgoing static virtual channel chunks.
    pub fn static_channel_chunk_size(&self) -> usize {
        self.x224_processor.static_channel_chunk_size()
    }

    pub fn set_enable_server_pointer(&mut self, enable_server_pointer: bool) {
        self.enable_server_pointer = enable_server_pointer;
    }

    /// Starts rendering MS-RDPEGDI drawing orders into the image, or stops with `None`.
    ///
    /// Enable it when the connector advertised drawing orders (`BitmapConfig::drawing_orders`), and again after each
    /// Deactivation-Reactivation Sequence: every call starts with empty caches.
    /// Without it, Orders updates only yield their RemoteApp windowing orders.
    pub fn set_drawing_orders(&mut self, config: Option<crate::DrawingOrdersConfig>) {
        self.fast_path_processor.set_drawing_orders(config);
    }

    /// Sets Window List support for the current activation.
    ///
    /// `None` preserves desktop-session behavior by ignoring windowing orders.
    pub fn set_window_support_level(&mut self, window_support_level: Option<WindowSupportLevel>) {
        self.window_support_level = window_support_level;
    }

    /// Rebuilds the fast-path processor for a [Deactivation-Reactivation Sequence].
    ///
    /// The shared bulk decompression history is retained. The server signals any history reset
    /// with the PACKET_FLUSHED and PACKET_AT_FRONT compression flags, which are applied per update.
    ///
    /// Drawing orders stop rendering; call [`ActiveStage::set_drawing_orders`] again.
    ///
    /// Returns `false` without changing the active stage when the negotiated static virtual
    /// channel chunk size is invalid.
    ///
    /// [Deactivation-Reactivation Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
    pub fn reactivate(
        &mut self,
        io_channel_id: u16,
        user_channel_id: u16,
        share_id: u32,
        enable_server_pointer: bool,
        pointer_software_rendering: bool,
        static_channel_chunk_size: usize,
    ) -> bool {
        if !self
            .x224_processor
            .set_static_channel_chunk_size(static_channel_chunk_size)
        {
            return false;
        }

        self.fast_path_processor = fast_path::ProcessorBuilder {
            io_channel_id,
            user_channel_id,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
        }
        .build();
        // The x224 processor encodes ShareDataPdu with the server's (possibly new) share_id.
        self.x224_processor.set_share_id(share_id);
        self.enable_server_pointer = enable_server_pointer;

        true
    }

    /// Encodes client-side graceful shutdown request. Note that upon sending this request,
    /// client should wait for server's ShutdownDenied PDU before closing the connection.
    ///
    /// Client-side graceful shutdown is defined in [MS-RDPBCGR]
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/27915739-8f77-487e-9927-55008af7fd68
    pub fn graceful_shutdown(&self) -> SessionResult<Vec<ActiveStageOutput>> {
        let mut frame = WriteBuf::new();
        self.x224_processor
            .encode_static(&mut frame, ShareDataPdu::ShutdownRequest)?;

        Ok(vec![ActiveStageOutput::ResponseFrame(frame.into_inner())])
    }

    /// Requests a full redraw of the negotiated desktop.
    fn request_full_refresh(&self, width: u16, height: u16) -> SessionResult<Vec<u8>> {
        debug_assert!(width != 0 && height != 0);
        let mut frame = WriteBuf::new();
        self.x224_processor.encode_static(
            &mut frame,
            ShareDataPdu::RefreshRectangle(RefreshRectanglePdu {
                areas_to_refresh: vec![InclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: width.saturating_sub(1),
                    bottom: height.saturating_sub(1),
                }],
            }),
        )?;
        Ok(frame.into_inner())
    }

    /// Requests a full redraw using a server-supported recovery PDU.
    ///
    /// A Suppress Output toggle is preferred when supported because it is the documented Refresh
    /// Rect workaround for affected Microsoft RDP servers.
    ///
    /// [MS-RDPBCGR 2.2.11.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/0be71491-0b01-402c-947d-080706ccf91b
    pub fn request_full_redraw(
        &self,
        width: u16,
        height: u16,
        refresh_rect_support: bool,
        suppress_output_support: bool,
    ) -> SessionResult<Vec<Vec<u8>>> {
        debug_assert!(width != 0 && height != 0);
        if suppress_output_support {
            return Ok(vec![
                self.encode_suppress_output(None)?,
                self.encode_suppress_output(Some((width, height)))?,
            ]);
        }

        if refresh_rect_support {
            return Ok(vec![self.request_full_refresh(width, height)?]);
        }

        Ok(Vec::new())
    }

    /// Encodes a [2.2.11.3.1] Suppress Output PDU Data (TS_SUPPRESS_OUTPUT_PDU).
    ///
    /// `None` stops the server's display updates, as a client does when its window is minimized.
    /// `Some((width, height))` resumes them for the whole desktop of that size, and the server repaints it.
    /// Send it only when the server advertised Suppress Output support in its General Capability Set.
    ///
    /// [2.2.11.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/0be71491-0b01-402c-947d-080706ccf91b
    pub fn encode_suppress_output(&self, resume: Option<(u16, u16)>) -> SessionResult<Vec<u8>> {
        let mut frame = WriteBuf::new();
        self.x224_processor.encode_static(
            &mut frame,
            ShareDataPdu::SuppressOutput(SuppressOutputPdu {
                desktop_rect: resume.map(|(width, height)| InclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: width.saturating_sub(1),
                    bottom: height.saturating_sub(1),
                }),
            }),
        )?;
        Ok(frame.into_inner())
    }

    /// Send a pdu on the static global channel. Typically used to send input events
    pub fn encode_static(&self, output: &mut WriteBuf, pdu: ShareDataPdu) -> SessionResult<usize> {
        let mut frame = WriteBuf::new();
        self.x224_processor.encode_static(&mut frame, pdu)?;

        let frame = self.secure_outgoing_frame(frame.into_inner())?;
        output.write_slice(&frame);
        Ok(frame.len())
    }

    /// Encodes an Initiate Multitransport Response on the negotiated MCS message channel.
    pub fn encode_multitransport_response(&self, response: &MultitransportResponsePdu) -> SessionResult<Vec<u8>> {
        let frame = self.x224_processor.encode_multitransport_response(response)?;
        self.secure_outgoing_frame(frame)
    }

    pub fn get_svc_processor<T: SvcProcessor + 'static>(&mut self) -> Option<&T> {
        self.x224_processor.get_svc_processor()
    }

    pub fn get_svc_processor_mut<T: SvcProcessor + 'static>(&mut self) -> Option<&mut T> {
        self.x224_processor.get_svc_processor_mut()
    }

    pub fn get_dvc<T: DvcClientProcessor + 'static>(&self) -> Option<DynamicChannelRef<'_, T>> {
        self.x224_processor.get_dvc::<T>()
    }

    pub fn get_dvc_mut<T: DvcClientProcessor + 'static>(&mut self) -> Option<DynamicChannelMut<'_, T>> {
        self.x224_processor.get_dvc_mut::<T>()
    }

    pub fn get_dvc_by_channel_id<T: DvcClientProcessor + 'static>(
        &self,
        channel_id: u32,
    ) -> Option<DynamicChannelRef<'_, T>> {
        self.x224_processor.get_dvc_by_channel_id(channel_id)
    }

    /// Returns whether the Display Control channel is available and has received server capabilities.
    ///
    /// `None` means no Display Control client is configured. `Some(false)` means it is configured
    /// but its dynamic channel is still opening or has not received its capabilities PDU.
    pub fn display_control_ready(&self) -> Option<bool> {
        let Some(dvc) = self.get_dvc::<DisplayControlClient>() else {
            return self
                .x224_processor
                .get_svc_processor::<DrdynvcClient>()
                .and_then(|drdynvc| drdynvc.has_registered_dvc::<DisplayControlClient>().then_some(false));
        };
        Some(dvc.processor().ready())
    }

    /// Completes the user's SVC request with data, required to sent it over the network and returns
    /// a buffer with encoded data.
    pub fn process_svc_processor_messages<C: SvcProcessor + 'static>(
        &self,
        messages: SvcProcessorMessages<C>,
    ) -> SessionResult<Vec<u8>> {
        let frame = self.x224_processor.process_svc_processor_messages(messages)?;
        self.secure_outgoing_frame(frame)
    }

    /// Secures an externally-constructed plaintext slow-path frame
    /// (TPKT+X224+MCS SendDataRequest) through the standard envelope.
    ///
    /// Used by the embedding client's MS_T120 announce replay: the T.124 payloads it sends
    /// have no ShareDataPdu variant, so the frame is built by hand and only
    /// the security envelope is delegated to the stage.
    pub fn secure_raw_frame(&self, frame: Vec<u8>) -> SessionResult<Vec<u8>> {
        self.secure_outgoing_frame(frame)
    }

    /// Completes an SVC request for a runtime-defined channel name.
    pub fn process_svc_messages_by_name(
        &self,
        channel_name: &ChannelName,
        messages: Vec<SvcMessage>,
    ) -> SessionResult<Vec<u8>> {
        let frame = self
            .x224_processor
            .process_svc_messages_by_name(channel_name, messages)?;
        self.secure_outgoing_frame(frame)
    }

    /// Marks the reliable UDP tunnel as available for DRDYNVC Soft-Sync.
    ///
    /// Call this after successfully sending the tunnel's Initiate Multitransport Response PDU.
    pub fn enable_reliable_udp_dvc_tunnel(&mut self) -> SessionResult<()> {
        self.get_svc_processor_mut::<DrdynvcClient>()
            .ok_or_else(|| SessionError::general("DRDYNVC static channel is not available"))?
            .enable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);
        Ok(())
    }

    /// Marks the reliable UDP tunnel as unavailable for future Soft-Sync requests.
    ///
    /// DVCs already routed through the tunnel are unaffected.
    pub fn disable_reliable_udp_dvc_tunnel(&mut self) -> SessionResult<()> {
        self.get_svc_processor_mut::<DrdynvcClient>()
            .ok_or_else(|| SessionError::general("DRDYNVC static channel is not available"))?
            .disable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);
        Ok(())
    }

    /// Marks the reliable UDP tunnel as being set up after its Initiate Multitransport Response was sent.
    ///
    /// A Soft-Sync request that selects it is held until [`Self::settle_reliable_udp_dvc_tunnel`].
    pub fn expect_reliable_udp_dvc_tunnel(&mut self) -> SessionResult<()> {
        self.get_svc_processor_mut::<DrdynvcClient>()
            .ok_or_else(|| SessionError::general("DRDYNVC static channel is not available"))?
            .expect_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);
        Ok(())
    }

    /// Ends the setup of the reliable UDP tunnel: it is ready when `ready` is true, and unavailable otherwise.
    ///
    /// Returns the encoded Soft-Sync response of a request held while the tunnel was being set up.
    pub fn settle_reliable_udp_dvc_tunnel(&mut self, ready: bool) -> SessionResult<Option<Vec<u8>>> {
        let response = self
            .get_svc_processor_mut::<DrdynvcClient>()
            .ok_or_else(|| SessionError::general("DRDYNVC static channel is not available"))?
            .settle_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP, ready)
            .map_err(SessionError::pdu)?;
        response
            .map(|response| {
                self.process_svc_processor_messages(SvcProcessorMessages::<DrdynvcClient>::new(vec![response]))
            })
            .transpose()
    }

    /// Returns whether the Soft-Sync response switched DVC traffic to the reliable UDP tunnel.
    pub fn reliable_udp_dvc_tunnel_in_use(&self) -> bool {
        self.x224_processor
            .get_svc_processor::<DrdynvcClient>()
            .is_some_and(|drdynvc| drdynvc.switched_to_tunnel(SoftSyncTunnelType::RELIABLE_UDP))
    }

    /// Returns the Soft-Sync tunnel selected for client messages on `channel_id`.
    pub fn dvc_tunnel_for_channel(&self, channel_id: u32) -> Option<SoftSyncTunnelType> {
        self.x224_processor
            .get_svc_processor::<DrdynvcClient>()?
            .tunnel_for_channel(channel_id)
    }

    /// Processes an unframed DRDYNVC PDU received through a multitransport tunnel.
    ///
    /// Response messages remain unframed so the caller can encode them with
    /// [`SvcMessage::encode_unframed_pdu`] and send them through the selected tunnel.
    ///
    /// The graphics pipeline is one of the channels Windows moves onto the tunnel, so completed
    /// EGFX frames are composited into `image` here exactly as [`Self::process`] does for DVC
    /// data carried over TCP. The resulting graphics updates are returned next to the batch.
    pub fn process_dvc_tunnel(
        &mut self,
        image: &mut DecodedImage,
        tunnel_type: SoftSyncTunnelType,
        payload: &[u8],
    ) -> SessionResult<(DvcMessageBatch, Vec<ActiveStageOutput>)> {
        self.damage_regions.clear();
        let batch = self
            .get_svc_processor_mut::<DrdynvcClient>()
            .ok_or_else(|| SessionError::general("DRDYNVC static channel is not available"))?
            .process_tunnel(tunnel_type, payload)
            .map_err(SessionError::pdu)?;
        let mut stage_outputs = Vec::new();
        self.push_graphics_pipeline_outputs(image, &mut stage_outputs)?;
        Ok((batch, stage_outputs))
    }

    /// Paints the H.264 pictures the graphics pipeline's asynchronous decoder returned, with the
    /// commands held back behind them, and sends the acknowledgements of the frames this completed.
    ///
    /// Call it when that decoder signals a returned picture ([`ironrdp_egfx::decode::H264Decoder::submit`]),
    /// and regularly while [`GraphicsPipelineClient::has_pending_decodes`], with `now` read from a
    /// monotonic clock: the pipeline flushes and then gives up pictures that stay pending
    /// ([`GraphicsPipelineClient::poll_decoded`]).
    /// Returns the frame to send and the graphics updates, like [`Self::process`], and nothing
    /// without a graphics pipeline.
    /// Returns an error when Soft-Sync routes the graphics pipeline through a multitransport tunnel.
    pub fn poll_graphics_pipeline(
        &mut self,
        image: &mut DecodedImage,
        now: MonotonicInstant,
    ) -> SessionResult<Vec<ActiveStageOutput>> {
        self.damage_regions.clear();
        let Some(mut gfx) = self.get_dvc_mut::<GraphicsPipelineClient>() else {
            return Ok(Vec::new());
        };
        let channel_id = gfx.channel_id();
        let messages = gfx.processor_mut().poll_decoded(now).map_err(SessionError::pdu)?;
        let mut stage_outputs = Vec::new();
        if !messages.is_empty() {
            let messages = ironrdp_dvc::encode_dvc_messages(channel_id, messages, ironrdp_svc::ChannelFlags::empty())
                .map_err(SessionError::encode)?;
            let batch = DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu)?;
            stage_outputs.push(ActiveStageOutput::ResponseFrame(self.encode_dvc_batch_over_tcp(batch)?));
        }
        self.push_graphics_pipeline_outputs(image, &mut stage_outputs)?;
        Ok(stage_outputs)
    }

    /// Adds the graphics updates the graphics pipeline completed to `stage_outputs`.
    fn push_graphics_pipeline_outputs(
        &mut self,
        image: &mut DecodedImage,
        stage_outputs: &mut Vec<ActiveStageOutput>,
    ) -> SessionResult<()> {
        let (region, window_updates) = self.drain_graphics_pipeline(image)?;
        if let Some(region) = region {
            stage_outputs.push(ActiveStageOutput::GraphicsUpdate(region));
        }
        if !window_updates.is_empty() {
            stage_outputs.push(ActiveStageOutput::WindowSurfaceUpdates(window_updates));
        }
        self.widen_to_full_refresh(image, stage_outputs);
        Ok(())
    }

    /// Prepares a resize request for routing over TCP or a Soft-Sync tunnel.
    ///
    /// If the Display Control Virtual Channel is not available, not yet connected, or has not
    /// received its required server capabilities PDU, this method returns `None`.
    pub fn prepare_resize(
        &mut self,
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_dims: Option<(u32, u32)>,
    ) -> Option<SessionResult<DvcMessageBatch>> {
        if let Some(dvc) = self.get_dvc::<DisplayControlClient>() {
            let channel_id = dvc.channel_id();
            let display_control = dvc.processor();
            if !display_control.ready() {
                debug!("Could not encode a resize: Display Control capabilities have not been received");
                return None;
            }
            let messages = match display_control.encode_single_primary_monitor(
                channel_id,
                width,
                height,
                scale_factor,
                physical_dims,
            ) {
                Ok(messages) => messages,
                Err(error) => return Some(Err(SessionError::encode(error))),
            };

            return Some(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu));
        }

        debug!("Could not encode a resize: Display Control Virtual Channel is not available");
        None
    }

    /// Fully encodes a resize request for sending over the Display Control Virtual Channel.
    ///
    /// If the Display Control Virtual Channel is not available, not yet connected, or has not
    /// received its required server capabilities PDU, this method returns `None`.
    /// Returns an error when Soft-Sync routes the channel through a multitransport tunnel.
    ///
    /// Per [2.2.2.2.1]:
    /// - The `width` MUST be greater than or equal to 200 pixels and less than or equal to 8192 pixels, and MUST NOT be an odd value.
    /// - The `height` MUST be greater than or equal to 200 pixels and less than or equal to 8192 pixels.
    /// - The `scale_factor` MUST be ignored if it is less than 100 percent or greater than 500 percent.
    /// - The `physical_dims` (width, height) MUST be ignored if either is less than 10 mm or greater than 10,000 mm.
    ///
    /// Use [`ironrdp_displaycontrol::pdu::MonitorLayoutEntry::adjust_display_size`] to adjust `width` and `height` before calling this function
    /// to ensure the display size is within the valid range.
    ///
    /// [2.2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/ea2de591-9203-42cd-9908-be7a55237d1c
    pub fn encode_resize(
        &mut self,
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_dims: Option<(u32, u32)>,
    ) -> Option<SessionResult<Vec<u8>>> {
        let prepared = self.prepare_resize(width, height, scale_factor, physical_dims)?;
        Some(prepared.and_then(|batch| self.encode_dvc_batch_over_tcp(batch)))
    }

    /// Returns the capabilities the server sent over the Display Control Virtual Channel, if any.
    pub fn display_control_capabilities(&self) -> Option<DisplayControlCapabilities> {
        self.get_dvc::<DisplayControlClient>()?
            .processor()
            .capabilities()
            .copied()
    }

    /// Prepares a complete monitor layout request for routing over TCP or a Soft-Sync tunnel.
    ///
    /// The layout carries every monitor with its position, orientation, physical size and scale
    /// factors, and is adapted to the server capabilities with
    /// [`DisplayControlMonitorLayout::fit_to_capabilities`] before it is encoded.
    ///
    /// If the Display Control Virtual Channel is not available, not yet connected, or has not
    /// received its required server capabilities PDU, this method returns `None`.
    pub fn prepare_monitor_layout(
        &mut self,
        layout: &DisplayControlMonitorLayout,
    ) -> Option<SessionResult<DvcMessageBatch>> {
        let Some(dvc) = self.get_dvc::<DisplayControlClient>() else {
            debug!("Could not encode a monitor layout: Display Control Virtual Channel is not available");
            return None;
        };
        let channel_id = dvc.channel_id();
        let display_control = dvc.processor();
        if !display_control.ready() {
            debug!("Could not encode a monitor layout: Display Control capabilities have not been received");
            return None;
        }
        let messages = match display_control.encode_monitor_layout(channel_id, layout) {
            Ok(messages) => messages,
            Err(error) => return Some(Err(SessionError::encode(error))),
        };
        Some(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu))
    }

    /// Fully encodes a complete monitor layout request for sending over the Display Control Virtual Channel.
    ///
    /// See [`Self::prepare_monitor_layout`]. Returns an error when Soft-Sync routes the channel
    /// through a multitransport tunnel.
    pub fn encode_monitor_layout(&mut self, layout: &DisplayControlMonitorLayout) -> Option<SessionResult<Vec<u8>>> {
        let prepared = self.prepare_monitor_layout(layout)?;
        Some(prepared.and_then(|batch| self.encode_dvc_batch_over_tcp(batch)))
    }

    /// Returns whether the RDPEI channel is available and ready (SC_READY / CS_READY exchanged).
    ///
    /// `None` means no RDPEI client is configured. `Some(false)` means it is registered but not
    /// yet ready (or currently suspended for touch/pen send purposes when checking readiness for
    /// injection — use [`Self::rdpei_can_send_touch`] for the send gate).
    pub fn rdpei_ready(&mut self) -> Option<bool> {
        let Some(dvc) = self.get_dvc::<RdpeiClient>() else {
            return self
                .get_svc_processor::<DrdynvcClient>()
                .and_then(|drdynvc| drdynvc.has_registered_dvc::<RdpeiClient>().then_some(false));
        };
        Some(dvc.processor().ready())
    }

    /// True when RDPEI is ready and the server has not suspended input.
    pub fn rdpei_can_send_touch(&mut self) -> bool {
        self.get_dvc::<RdpeiClient>()
            .is_some_and(|dvc| dvc.processor().ready() && !dvc.processor().is_suspended())
    }

    /// What the RDPEI channel accepts right now; nothing when it is missing or closed.
    pub fn rdpei_input_state(&self) -> ironrdp_rdpei::RdpeiInputState {
        self.get_dvc::<RdpeiClient>()
            .map(|dvc| dvc.processor().input_state())
            .unwrap_or_default()
    }

    /// Prepares a touch event for routing over TCP or a Soft-Sync tunnel.
    ///
    /// Returns `None` when the channel is unavailable.
    /// Returns an error when the channel is not ready or suspended, or when the request cannot be encoded or batched.
    pub fn prepare_rdpei_touch(
        &mut self,
        event: ironrdp_rdpei::pdu::TouchEventPdu,
    ) -> Option<SessionResult<DvcMessageBatch>> {
        if let Some(dvc) = self.get_dvc::<RdpeiClient>() {
            let channel_id = dvc.channel_id();
            let rdpei = dvc.processor();
            if !rdpei.ready() {
                return Some(Err(SessionError::general("RDPEI channel is not ready")));
            }
            if rdpei.is_suspended() {
                return Some(Err(SessionError::general("RDPEI input is suspended")));
            }
            let messages = match rdpei.encode_touch_event(channel_id, event) {
                Ok(messages) => messages,
                Err(error) => return Some(Err(SessionError::encode(error))),
            };
            return Some(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu));
        } else {
            debug!("Could not encode RDPEI touch: Input Virtual Channel is not available");
        }
        None
    }

    /// Fully encodes a touch event for the RDPEI dynamic channel.
    ///
    /// Returns `None` when the channel is unavailable.
    /// Returns an error when preparation fails or Soft-Sync routes the channel through a multitransport tunnel.
    pub fn encode_rdpei_touch(&mut self, event: ironrdp_rdpei::pdu::TouchEventPdu) -> Option<SessionResult<Vec<u8>>> {
        let prepared = self.prepare_rdpei_touch(event)?;
        Some(prepared.and_then(|batch| self.encode_dvc_batch_over_tcp(batch)))
    }

    /// Prepares a dismiss-hovering-touch-contact PDU for routing over TCP or a Soft-Sync tunnel.
    pub fn prepare_rdpei_dismiss_hovering(&mut self, contact_id: u8) -> Option<SessionResult<DvcMessageBatch>> {
        if let Some(dvc) = self.get_dvc::<RdpeiClient>() {
            let channel_id = dvc.channel_id();
            let rdpei = dvc.processor();
            if !rdpei.ready() {
                debug!("Could not encode RDPEI dismiss hovering: channel is not ready");
                return None;
            }
            let messages = match rdpei.encode_dismiss_hovering(channel_id, contact_id) {
                Ok(messages) => messages,
                Err(error) => return Some(Err(SessionError::encode(error))),
            };
            return Some(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu));
        }
        None
    }

    /// Fully encodes a dismiss-hovering-touch-contact PDU on the RDPEI channel.
    ///
    /// Returns an error when Soft-Sync routes the channel through a multitransport tunnel.
    pub fn encode_rdpei_dismiss_hovering(&mut self, contact_id: u8) -> Option<SessionResult<Vec<u8>>> {
        let prepared = self.prepare_rdpei_dismiss_hovering(contact_id)?;
        Some(prepared.and_then(|batch| self.encode_dvc_batch_over_tcp(batch)))
    }

    /// Prepares a pen event for routing over TCP or a Soft-Sync tunnel.
    ///
    /// Returns `None` when the channel is unavailable, not ready, suspended, or pen is not allowed.
    pub fn prepare_rdpei_pen(
        &mut self,
        event: ironrdp_rdpei::pdu::PenEventPdu,
    ) -> Option<SessionResult<DvcMessageBatch>> {
        if let Some(dvc) = self.get_dvc::<RdpeiClient>() {
            let channel_id = dvc.channel_id();
            let rdpei = dvc.processor();
            if !rdpei.ready() {
                debug!("Could not encode RDPEI pen: channel is not ready");
                return None;
            }
            if rdpei.is_suspended() {
                debug!("Could not encode RDPEI pen: input is suspended");
                return None;
            }
            if !rdpei.pen_allowed() {
                debug!("Could not encode RDPEI pen: pen not allowed for negotiated version");
                return None;
            }
            let messages = match rdpei.encode_pen_event(channel_id, event) {
                Ok(messages) => messages,
                Err(error) => return Some(Err(SessionError::encode(error))),
            };
            return Some(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu));
        } else {
            debug!("Could not encode RDPEI pen: Input Virtual Channel is not available");
        }
        None
    }

    /// Fully encodes a pen event for the RDPEI dynamic channel.
    ///
    /// Returns `None` when the channel is unavailable, not ready, suspended, or pen is not allowed.
    /// Returns an error when Soft-Sync routes the channel through a multitransport tunnel.
    pub fn encode_rdpei_pen(&mut self, event: ironrdp_rdpei::pdu::PenEventPdu) -> Option<SessionResult<Vec<u8>>> {
        let prepared = self.prepare_rdpei_pen(event)?;
        Some(prepared.and_then(|batch| self.encode_dvc_batch_over_tcp(batch)))
    }

    pub fn encode_dvc_messages(&mut self, messages: Vec<SvcMessage>) -> SessionResult<Vec<u8>> {
        self.process_svc_processor_messages(SvcProcessorMessages::<DrdynvcClient>::new(messages))
    }

    fn encode_dvc_batch_over_tcp(&mut self, batch: DvcMessageBatch) -> SessionResult<Vec<u8>> {
        if self.dvc_tunnel_for_channel(batch.channel_id()).is_some() {
            return Err(SessionError::general(
                "dynamic channel is routed through a multitransport tunnel",
            ));
        }

        self.encode_dvc_messages(batch.into_messages())
    }
}

#[derive(Debug)]
pub enum ActiveStageOutput {
    ResponseFrame(Vec<u8>),
    GraphicsUpdate(InclusiveRectangle),
    PointerDefault,
    PointerHidden,
    PointerPosition {
        x: u16,
        y: u16,
    },
    PointerBitmap(Arc<DecodedPointer>),
    /// Server-reported remote monitor layout ([MS-RDPBCGR] 2.2.12.1).
    MonitorLayout(Vec<Monitor>),
    /// Decoded Windowing Alternate Secondary Drawing Orders ([MS-RDPERP] 2.2.1.3).
    ///
    /// The orders come from one slow-path or Fast-Path Orders update, in wire order,
    /// and are only forwarded when window support was negotiated.
    ///
    /// Other drawing orders in the same update are rendered into the session image when
    /// [`ActiveStage::set_drawing_orders`] enabled them.
    /// Otherwise the update is decoded only up to the first of them, since their framing depends
    /// on drawing-order state that is then not kept, and the update is logged as a warning.
    ///
    /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
    WindowingOrders(Vec<WindowingOrder>),
    /// RemoteApp window pixels from graphics pipeline surfaces mapped to RAIL windows
    /// with [2.2.2.20] RDPGFX_MAP_SURFACE_TO_WINDOW_PDU or
    /// [2.2.2.23] RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU.
    ///
    /// These surfaces are not part of the session image; the consumer paints each
    /// region into the window it names.
    ///
    /// [2.2.2.20]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/2ec1357c-ee65-4d9b-89f3-8fc49348c92a
    /// [2.2.2.23]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/22fc0ec7-38ce-4d9d-ad6d-93a0e9f3c38c
    WindowSurfaceUpdates(Vec<WindowUpdate>),
    Terminate(GracefulDisconnectReason),
    /// Server Save Session Info notification ([MS-RDPBCGR] 2.2.10.1).
    ///
    /// This value-free event deliberately excludes server-provided session details, which can
    /// include credentials and auto-reconnect cookies.
    SaveSessionInfo {
        /// Whether the notification unambiguously reports a completed logon.
        logon_complete: bool,
    },
    /// The ID of the remote session, reported with a completed logon ([\[MS-RDPBCGR\] 2.2.10.1.1]).
    ///
    /// It precedes the [`ActiveStageOutput::SaveSessionInfo`] output of the same notification.
    ///
    /// [\[MS-RDPBCGR\] 2.2.10.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    SessionId(u32),
    /// Received a Server Deactivate All PDU. The consumer should execute the [Deactivation-Reactivation Sequence].
    ///
    /// [Deactivation-Reactivation Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
    DeactivateAll,
    /// Server Initiate Multitransport Request. The application should establish a
    /// sideband UDP transport using the provided request parameters.
    ///
    /// See [\[MS-RDPBCGR\] 2.2.15.1].
    ///
    /// [\[MS-RDPBCGR\] 2.2.15.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/de783158-8b01-4818-8fb0-62523a5b3490
    MultitransportRequest(MultitransportRequestPdu),
    /// Server-reported network characteristics ([\[MS-RDPBCGR\] 2.2.14.1.5]).
    ///
    /// Contains an [`AutoDetectRequest::NetworkCharacteristicsResult`] with
    /// RTT and/or bandwidth measurements computed by the server.
    ///
    /// See [\[MS-RDPBCGR\] 2.2.14.1.5].
    ///
    /// [\[MS-RDPBCGR\] 2.2.14.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/228ffc5c-b60c-4d3e-9781-ac613f822fdf
    AutoDetect(AutoDetectRequest),
    /// Server Auto-Reconnect Cookie ([\[MS-RDPBCGR\] 2.2.4.2]), received in a Save
    /// Session Info PDU.
    ///
    /// Hold this and pass it to `ClientConnector::with_auto_reconnect_cookie` when
    /// reconnecting after an ungraceful disconnect, so the server can reattach the
    /// session without a fresh logon. It can arrive more than once per session,
    /// since the server regenerates it hourly; keep the most recent.
    ///
    /// [\[MS-RDPBCGR\] 2.2.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/18f4f605-0ee3-4175-8a62-cf8775252547
    AutoReconnectCookie(ServerAutoReconnect),
    /// Logon error or warning notification ([\[MS-RDPBCGR\] 2.2.10.1.1.4.1.1]), received in a
    /// Save Session Info PDU.
    ///
    /// [\[MS-RDPBCGR\] 2.2.10.1.1.4.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/845eb789-6edf-453a-8b0e-c976823d1f72
    LogonErrors(LogonErrorsInfo),
    /// Server rejected the automatic reconnection attempt.
    AutoReconnectFailed,
    /// The server sent a Server Redirection PDU ([MS-RDPBCGR] 2.2.13).
    ///
    /// The consumer should close the connection and reconnect to the target it describes, as for
    /// `ConnectionOutcome::Redirected` during the connection sequence.
    ServerRedirection(Box<ServerRedirectionPdu>),
    /// The toggle keys that are on in the session, from a Set Keyboard Indicators PDU
    /// ([\[MS-RDPBCGR\] 2.2.8.2.1.1]).
    ///
    /// A client that mirrors the remote lock keys can update its local keyboard LEDs or toggle
    /// state from it.
    ///
    /// [\[MS-RDPBCGR\] 2.2.8.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/0d335d85-0bb7-4694-a58d-8ddefb447dab
    KeyboardIndicators(KeyboardIndicators),
    /// The state of the session's Input Method Editor, from a Set Keyboard IME Status PDU
    /// ([\[MS-RDPBCGR\] 2.2.8.2.2.1]).
    ///
    /// [\[MS-RDPBCGR\] 2.2.8.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/969d80fd-7ae0-4123-89a5-b5e53204d0df
    KeyboardImeStatus(SetKeyboardImeStatusPdu),
    /// The server asks the client to beep, with a Play Sound PDU ([\[MS-RDPBCGR\] 2.2.9.1.1.5.1]).
    ///
    /// [\[MS-RDPBCGR\] 2.2.9.1.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/4c1683b2-3a92-4319-8f7e-2318b3546c02
    PlaySound(PlaySoundPdu),
    /// Progress of a broker preparing the session, from a Status Info PDU ([\[MS-RDPBCGR\] 2.2.5.2]).
    ///
    /// [`StatusCode::description`] gives a short text for the known codes.
    ///
    /// [\[MS-RDPBCGR\] 2.2.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/21cda270-0923-4302-898a-1b89f4c4904d
    ServerStatus(StatusCode),
}

impl TryFrom<x224::ProcessorOutput> for ActiveStageOutput {
    type Error = SessionError;

    fn try_from(value: x224::ProcessorOutput) -> Result<Self, Self::Error> {
        match value {
            x224::ProcessorOutput::ResponseFrame(frame) => Ok(Self::ResponseFrame(frame)),
            x224::ProcessorOutput::Disconnect(desc) => {
                let desc = match desc {
                    x224::DisconnectDescription::McsDisconnect(reason) => match reason {
                        mcs::DisconnectReason::ProviderInitiated => GracefulDisconnectReason::ServerInitiated,
                        mcs::DisconnectReason::UserRequested => GracefulDisconnectReason::UserInitiated,
                        other => GracefulDisconnectReason::Other(other.description().to_owned()),
                    },
                    x224::DisconnectDescription::ErrorInfo(info) => GracefulDisconnectReason::Other(info.description()),
                };

                Ok(Self::Terminate(desc))
            }
            x224::ProcessorOutput::SaveSessionInfo { logon_complete } => Ok(Self::SaveSessionInfo { logon_complete }),
            x224::ProcessorOutput::SessionId(session_id) => Ok(Self::SessionId(session_id)),
            x224::ProcessorOutput::DeactivateAll => Ok(Self::DeactivateAll),
            x224::ProcessorOutput::MultitransportRequest(pdu) => Ok(Self::MultitransportRequest(pdu)),
            x224::ProcessorOutput::AutoDetect(request) => Ok(Self::AutoDetect(request)),
            x224::ProcessorOutput::AutoReconnectCookie(cookie) => Ok(Self::AutoReconnectCookie(cookie)),
            x224::ProcessorOutput::LogonErrors(errors) => Ok(Self::LogonErrors(errors)),
            x224::ProcessorOutput::AutoReconnectFailed => Ok(Self::AutoReconnectFailed),
            x224::ProcessorOutput::MonitorLayout(monitors) => Ok(Self::MonitorLayout(monitors)),
            x224::ProcessorOutput::ServerRedirection(redirection) => Ok(Self::ServerRedirection(redirection)),
            x224::ProcessorOutput::KeyboardIndicators(indicators) => Ok(Self::KeyboardIndicators(indicators)),
            x224::ProcessorOutput::KeyboardImeStatus(status) => Ok(Self::KeyboardImeStatus(status)),
            x224::ProcessorOutput::PlaySound(sound) => Ok(Self::PlaySound(sound)),
            x224::ProcessorOutput::ServerStatus(status) => Ok(Self::ServerStatus(status)),
            // GraphicsUpdate and PointerUpdate are consumed in ActiveStage::process()
            // before reaching this conversion.
            x224::ProcessorOutput::GraphicsUpdate(_) | x224::ProcessorOutput::PointerUpdate(_) => Err(
                SessionError::general("slow-path graphics/pointer updates should be handled before this conversion"),
            ),
        }
    }
}

/// Reasons for graceful disconnect. This type provides GUI-friendly descriptions for
/// disconnect reasons.
#[derive(Debug, Clone)]
pub enum GracefulDisconnectReason {
    UserInitiated,
    ServerInitiated,
    Other(String),
}

impl GracefulDisconnectReason {
    pub fn description(&self) -> String {
        match self {
            GracefulDisconnectReason::UserInitiated => "user initiated disconnect".to_owned(),
            GracefulDisconnectReason::ServerInitiated => "server initiated disconnect".to_owned(),
            GracefulDisconnectReason::Other(description) => description.clone(),
        }
    }
}

impl core::fmt::Display for GracefulDisconnectReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.description())
    }
}

/// Parse and process a slow-path graphics update through the shared bitmap pipeline.
fn process_slow_path_graphics(
    fast_path_processor: &mut fast_path::Processor,
    image: &mut DecodedImage,
    window_support_level: Option<WindowSupportLevel>,
    data: &[u8],
) -> SessionResult<(Vec<UpdateKind>, Option<Vec<WindowingOrder>>)> {
    let mut src = ReadCursor::new(data);
    let update_type = slow_path::read_graphics_update_type(&mut src).map_err(SessionError::decode)?;

    match update_type {
        GraphicsUpdateType::Bitmap => {
            let bitmap = slow_path::decode_slow_path_bitmap(&mut src).map_err(SessionError::decode)?;
            fast_path_processor
                .process_bitmap_update(image, bitmap)
                .map(|updates| (updates, None))
        }
        GraphicsUpdateType::Orders => {
            // With drawing orders on, the windowing orders are forwarded by `push_processor_updates`.
            if let Some(updates) = fast_path_processor.process_slow_path_orders(image, &mut src)? {
                return Ok((updates, None));
            }
            let Some(window_support_level) = window_support_level else {
                return Ok((Vec::new(), None));
            };
            let orders = try_decode_slow_path_windowing_orders(&mut src).map_err(SessionError::decode)?;
            validate_windowing_orders_support(&orders, window_support_level)?;
            Ok((Vec::new(), Some(orders.orders)))
        }
        GraphicsUpdateType::Palette => {
            fast_path_processor.process_palette_update(data);
            Ok((Vec::new(), None))
        }
        // Synchronize is an artifact from the T.128 multipoint protocol
        // and carries no data. Safe to ignore.
        GraphicsUpdateType::Synchronize => {
            debug!("Ignoring slow-path synchronize update");
            Ok((Vec::new(), None))
        }
    }
}

fn process_fast_path_windowing_orders(
    window_support_level: Option<WindowSupportLevel>,
    data: &[u8],
) -> SessionResult<Option<Vec<WindowingOrder>>> {
    let Some(window_support_level) = window_support_level else {
        return Ok(None);
    };

    let mut src = ReadCursor::new(data);
    let orders = try_decode_fast_path_windowing_orders(&mut src).map_err(SessionError::decode)?;
    validate_windowing_orders_support(&orders, window_support_level)?;
    Ok(Some(orders.orders))
}

/// Checks windowing orders decoded along with drawing orders against the negotiated support.
///
/// Returns `None`, dropping them, when Window List support was not negotiated.
fn forward_windowing_orders(
    window_support_level: Option<WindowSupportLevel>,
    orders: Vec<WindowingOrder>,
) -> SessionResult<Option<Vec<WindowingOrder>>> {
    let Some(window_support_level) = window_support_level else {
        trace!(
            count = orders.len(),
            "Dropping windowing orders without negotiated Window List support"
        );
        return Ok(None);
    };
    let update = WindowingOrdersUpdate {
        orders,
        contains_non_window_orders: false,
    };
    validate_windowing_orders_support(&update, window_support_level)?;
    Ok(Some(update.orders))
}

fn validate_windowing_orders_support(
    orders: &WindowingOrdersUpdate,
    window_support_level: WindowSupportLevel,
) -> SessionResult<()> {
    if orders.contains_non_window_orders {
        warn!(
            decoded_orders = orders.orders.len(),
            "Orders update mixes windowing orders with other drawing orders; orders after the first non-windowing order are dropped"
        );
    }

    if window_support_level == WindowSupportLevel::SupportedEx
        || !orders.orders.iter().any(|order| order.requires_extended_support())
    {
        return Ok(());
    }

    Err(SessionError::general(
        "received extended window order fields without negotiated extended window support",
    ))
}

/// Parse and process a slow-path pointer update through the shared pointer pipeline.
fn process_slow_path_pointer(
    fast_path_processor: &mut fast_path::Processor,
    image: &mut DecodedImage,
    data: &[u8],
) -> SessionResult<Vec<UpdateKind>> {
    let mut src = ReadCursor::new(data);
    let pointer = slow_path::decode_slow_path_pointer(&mut src).map_err(SessionError::decode)?;
    fast_path_processor.process_pointer_update(image, pointer)
}

/// What [`composite_graphics_pipeline`] did to the image.
#[derive(Debug)]
#[non_exhaustive]
pub struct CompositedGraphics {
    /// The image was resized and cleared for a `ResetGraphics`. `region` covers
    /// only what was painted since, and is `None` when nothing was, so the
    /// caller remembers the reset and repaints the whole image at its next
    /// paint, as [`ActiveStage`] does with its next graphics update.
    pub reset: bool,
    /// The union of the regions changed, or `None` when nothing changed.
    pub region: Option<InclusiveRectangle>,
    /// Each region changed.
    pub regions: Vec<InclusiveRectangle>,
    /// The RemoteApp window regions, which are not part of the image.
    pub window_updates: Vec<WindowUpdate>,
}

/// Composite what `gfx` has decoded since the last call into `image`: follow a
/// pending `ResetGraphics`, then apply each completed-frame output region.
/// Also take the RemoteApp window regions, which are not part of `image`.
///
/// [`ActiveStage`] does this after each PDU for a [`GraphicsPipelineClient`]
/// registered on its dynamic channels. Call it directly for one that runs
/// elsewhere, such as on a thread of its own so that a slow H.264 decode
/// doesn't hold up the session's other channels. The caller then also:
///
/// - registers in its place a [`DvcClientProcessor`] named
///   [`ironrdp_egfx::CHANNEL_NAME`] that forwards each message to the
///   pipeline;
/// - sends the pipeline's replies (capabilities, frame acknowledgements):
///   wraps them with [`ironrdp_dvc::encode_dvc_messages`] for the channel,
///   then, if [`ActiveStage::dvc_tunnel_for_channel`] names a Soft-Sync
///   tunnel, sends each one's [`SvcMessage::encode_unframed_pdu`] through
///   it, and otherwise encodes them for TCP with
///   [`ActiveStage::encode_dvc_messages`];
/// - shares `image` with the session under a lock, since other updates
///   (bitmaps, the pointer) write to it too;
/// - paints each of `window_updates` into the window it names, as
///   [`ActiveStage`] returns them in [`ActiveStageOutput::WindowSurfaceUpdates`];
/// - tracks the regions itself: they don't reach
///   [`ActiveStage::take_damage_regions`].
pub fn composite_graphics_pipeline(
    gfx: &mut GraphicsPipelineClient,
    image: &mut DecodedImage,
) -> SessionResult<CompositedGraphics> {
    let output_reset = gfx.take_output_reset();
    if let Some((width, height)) = output_reset {
        image.reset_preserving_pointer(width, height)?;
    }
    let (region, regions) =
        composite_graphics_updates(image, gfx.drain_output().into_iter().map(|u| (u.region, u.data)))?;
    Ok(CompositedGraphics {
        reset: output_reset.is_some(),
        region,
        regions,
        window_updates: gfx.drain_window_updates(),
    })
}

/// Apply every compositor delta to `image` and return their union and exact applied regions.
///
/// The union preserves the single full-frame copy used by existing consumers.
/// Opt-in dirty-region consumers use the exact list instead, avoiding a nearly full
/// bounding-box copy for sparse updates.
#[cfg_attr(feature = "__test", visibility::make(pub))]
fn composite_graphics_updates(
    image: &mut DecodedImage,
    updates: impl IntoIterator<Item = (ExclusiveRectangle, Vec<u8>)>,
) -> SessionResult<(Option<InclusiveRectangle>, Vec<InclusiveRectangle>)> {
    let mut dirty: Option<InclusiveRectangle> = None;
    let mut regions = Vec::new();
    for (region, data) in updates {
        // egfx maps regions with exclusive right/bottom; the session's InclusiveRectangle
        // is one-past-inclusive. Compositor updates are always non-empty, so the
        // saturating decrements never underflow a real region.
        let region = InclusiveRectangle {
            left: region.left,
            top: region.top,
            right: region.right.saturating_sub(1),
            bottom: region.bottom.saturating_sub(1),
        };

        // `apply_rgba32` reports rejection by returning `InclusiveRectangle::empty()`,
        // which is `(0, 0, 0, 0)` and not distinguishable from a real 1x1 update at the
        // origin. Checking fit here first, rather than branching on that return value,
        // means the delta is skipped outright rather than folded into the accumulator
        // as a phantom region. A successful ResetGraphics resizes `image` to the
        // compositor output before deltas are drained; this guard remains for deltas
        // received before the first reset and future accounting mismatches.
        let fits = region.left <= region.right
            && region.top <= region.bottom
            && region.right < image.width()
            && region.bottom < image.height();
        if !fits {
            warn!(
                ?region,
                image_width = image.width(),
                image_height = image.height(),
                "Dropping a compositor delta outside the image bounds"
            );
            continue;
        }

        let applied = image.apply_rgba32(&data, &region, false)?;
        regions.push(applied.clone());
        dirty = Some(match dirty {
            Some(acc) => acc.union(&applied),
            None => applied,
        });
    }
    Ok((dirty, regions))
}

#[cfg(test)]
mod tests {
    use core::any::TypeId;

    use super::*;
    use ironrdp_core::{Decode as _, encode_vec};
    use ironrdp_displaycontrol::pdu::{DisplayControlPdu, MonitorLayoutEntry};
    use ironrdp_dvc::pdu::{
        ClosePdu, CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu, SoftSyncChannelList, SoftSyncRequestPdu,
    };
    use ironrdp_graphics::image_processing::PixelFormat;
    use ironrdp_pdu::gcc::MonitorFlags;
    use ironrdp_pdu::input::MousePdu;
    use ironrdp_pdu::input::fast_path::KeyboardFlags;
    use ironrdp_pdu::input::mouse::PointerFlags;
    use ironrdp_pdu::pointer::{ColorPointerAttribute, Point16, PointerAttribute};
    use ironrdp_rdpei::pdu::{PenEventPdu, RdpInputProtocolVersion, RdpeiPdu, ScReadyPdu, TouchEventPdu};

    #[test]
    fn full_redraw_prefers_suppress_output_toggle_when_supported() {
        let stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
            security: None,
        }
        .build();

        let suppress_output_frames = stage.request_full_redraw(1024, 768, true, true).unwrap();
        assert_eq!(suppress_output_frames.len(), 2);
        assert!(suppress_output_frames.iter().all(|frame| !frame.is_empty()));

        assert_eq!(stage.request_full_redraw(1024, 768, true, false).unwrap().len(), 1);
        assert!(stage.request_full_redraw(1024, 768, false, false).unwrap().is_empty());
    }

    #[test]
    fn suppress_output_stops_updates_or_resumes_the_whole_desktop() {
        let stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
            security: None,
        }
        .build();

        // oracle: spec MS-RDPBCGR §2.2.11.3.1 for the PDU, §2.2.8.1.1.1.1 and §2.2.8.1.1.1.2 for its headers.
        // The bytes are written by hand, not produced by the encoder.
        // Of the stream priorities the spec allows, `encode_share_data` writes STREAM_MED for every PDU.
        // It also writes the length of what follows the Share Data Header as uncompressedLength.
        #[rustfmt::skip]
        let suppress: &[u8] = &[
            0x03, 0x00, 0x00, 0x24, // TPKT header, length 36
            0x02, 0xf0, 0x80, // X.224 Data TPDU
            0x64, 0x00, 0x00, 0x03, 0xeb, 0x70, 0x16, // MCS Send Data Request: user 1001, I/O channel 1003, 22 bytes
            0x16, 0x00, 0x17, 0x00, 0xe9, 0x03, // Share Control Header: totalLength 22, PDUTYPE_DATAPDU, source 1001
            0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x04, 0x00, // Share Data Header: shareID 1, pad1, streamID STREAM_MED (0x02), uncompressedLength 4
            0x23, 0x00, 0x00, 0x00, // pduType2 PDUTYPE2_SUPPRESS_OUTPUT, not compressed
            0x00, 0x00, 0x00, 0x00, // allowDisplayUpdates SUPPRESS_DISPLAY_UPDATES, pad, no desktopRect
        ];
        #[rustfmt::skip]
        let resume: &[u8] = &[
            0x03, 0x00, 0x00, 0x2c, // TPKT header, length 44
            0x02, 0xf0, 0x80, // X.224 Data TPDU
            0x64, 0x00, 0x00, 0x03, 0xeb, 0x70, 0x1e, // MCS Send Data Request: user 1001, I/O channel 1003, 30 bytes
            0x1e, 0x00, 0x17, 0x00, 0xe9, 0x03, // Share Control Header: totalLength 30, PDUTYPE_DATAPDU, source 1001
            0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x0c, 0x00, // Share Data Header: shareID 1, pad1, streamID STREAM_MED (0x02), uncompressedLength 12
            0x23, 0x00, 0x00, 0x00, // pduType2 PDUTYPE2_SUPPRESS_OUTPUT, not compressed
            0x01, 0x00, 0x00, 0x00, // allowDisplayUpdates ALLOW_DISPLAY_UPDATES, pad
            0x00, 0x00, 0x00, 0x00, 0xff, 0x03, 0xff, 0x02, // desktopRect: inclusive 0, 0, 1023, 767
        ];

        assert_eq!(stage.encode_suppress_output(None).unwrap(), suppress);
        assert_eq!(stage.encode_suppress_output(Some((1024, 768))).unwrap(), resume);
    }

    #[test]
    fn multitransport_response_encoder_is_exposed_through_active_stage() {
        let stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: Some(1004),
            share_id: 1,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
            security: None,
        }
        .build();
        let response = MultitransportResponsePdu::success(42);

        assert_eq!(
            stage
                .encode_multitransport_response(&response)
                .expect("encode through ActiveStage"),
            stage
                .x224_processor
                .encode_multitransport_response(&response)
                .expect("encode through X.224 processor")
        );
    }

    #[test]
    fn fastpath_input_splits_at_event_limit() {
        let mut stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
            security: None,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 1, 1);
        let events = (0..=u8::MAX)
            .map(|code| FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), u16::from(code)))
            .collect::<Vec<_>>();

        let output = stage.process_fastpath_input(&mut image, &events).unwrap();
        let input_frames = output
            .into_iter()
            .map(|output| {
                let ActiveStageOutput::ResponseFrame(frame) = output else {
                    panic!("expected a fast-path input frame");
                };
                FastPathInput::decode(&mut ReadCursor::new(&frame)).unwrap()
            })
            .collect::<Vec<_>>();

        assert_eq!(
            input_frames
                .iter()
                .map(|input| input.input_events().len())
                .collect::<Vec<_>>(),
            [FastPathInput::MAX_EVENTS, 1]
        );
        assert_eq!(
            input_frames
                .iter()
                .flat_map(FastPathInput::input_events)
                .collect::<Vec<_>>(),
            events.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn fastpath_input_renders_the_last_mouse_position_in_a_batch() {
        let mut stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: true,
            security: None,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 8, 8);
        image
            .update_pointer(Arc::new(DecodedPointer {
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                bitmap_data: vec![0xff; 4],
            }))
            .expect("set software pointer");
        let mouse_move = |x, y| {
            FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: x,
                y_position: y,
            })
        };

        let output = stage
            .process_fastpath_input(&mut image, &[mouse_move(1, 1), mouse_move(5, 5)])
            .expect("process batched mouse input");
        let region = output
            .iter()
            .find_map(|output| match output {
                ActiveStageOutput::GraphicsUpdate(region) => Some(region),
                _ => None,
            })
            .expect("software pointer movement redraw");
        assert_eq!(
            *region,
            InclusiveRectangle {
                left: 0,
                top: 0,
                right: 5,
                bottom: 5,
            }
        );
    }

    #[test]
    fn monitor_layout_is_forwarded_from_x224() {
        let monitors = vec![Monitor {
            left: 0,
            top: 0,
            right: 799,
            bottom: 599,
            flags: MonitorFlags::PRIMARY,
        }];

        let output = ActiveStageOutput::try_from(x224::ProcessorOutput::MonitorLayout(monitors.clone()))
            .expect("monitor layout should be forwarded from X.224");

        let ActiveStageOutput::MonitorLayout(actual) = output else {
            panic!("expected a monitor layout output");
        };
        assert_eq!(actual, monitors);
    }

    #[test]
    fn slow_path_palette_applies_to_indexed_pointer() {
        let mut palette_data = vec![0; 8 + 256 * 3];
        palette_data[0..2].copy_from_slice(&0x0002u16.to_le_bytes());
        palette_data[4..8].copy_from_slice(&256u32.to_le_bytes());
        palette_data[8 + 3..8 + 6].copy_from_slice(&[0x10, 0x20, 0x30]);

        let mut processor = fast_path::ProcessorBuilder {
            io_channel_id: 0,
            user_channel_id: 0,
            share_id: 0,
            enable_server_pointer: true,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 1, 1);

        let (palette_updates, windowing_orders) =
            process_slow_path_graphics(&mut processor, &mut image, None, &palette_data)
                .expect("slow-path palette update should succeed");
        assert!(palette_updates.is_empty());
        assert!(windowing_orders.is_none());

        let pointer = PointerAttribute {
            xor_bpp: 8,
            color_pointer: ColorPointerAttribute {
                cache_index: 0,
                hot_spot: Point16 { x: 0, y: 0 },
                width: 1,
                height: 1,
                xor_mask: &[1, 0],
                and_mask: &[0, 0],
            },
        };
        let pointer_updates = processor
            .process_pointer_update(&mut image, PointerUpdateData::New(pointer))
            .expect("indexed pointer should decode with slow-path palette");

        let [UpdateKind::PointerBitmap(pointer)] = pointer_updates.as_slice() else {
            panic!("expected an accelerated pointer bitmap");
        };
        assert_eq!(pointer.bitmap_data, [0x10, 0x20, 0x30, 0xff]);
    }

    fn window_order(fields_present: u32) -> Vec<u8> {
        let mut order = Vec::new();
        order.push(0x2e);
        let client_area_size = (fields_present & 0x0001_0000 != 0).then_some([0; 8]);
        let order_size: u16 = if client_area_size.is_some() { 19 } else { 11 };
        order.extend_from_slice(&order_size.to_le_bytes());
        order.extend_from_slice(&fields_present.to_le_bytes());
        order.extend_from_slice(&7u32.to_le_bytes());
        if let Some(client_area_size) = client_area_size {
            order.extend_from_slice(&client_area_size);
        }
        order
    }

    fn slow_path_orders_update(order: &[u8]) -> Vec<u8> {
        let mut update = Vec::new();
        update.extend_from_slice(&0u16.to_le_bytes());
        update.extend_from_slice(&0u16.to_le_bytes());
        update.extend_from_slice(&1u16.to_le_bytes());
        update.extend_from_slice(&0u16.to_le_bytes());
        update.extend_from_slice(order);
        update
    }

    // oracle: spec MS-RDPERP §2.2.1.1.2 (orders are only valid after Window List support is negotiated)
    #[test]
    fn slow_path_windowing_orders_require_negotiated_support() {
        let mut processor = fast_path::ProcessorBuilder {
            io_channel_id: 0,
            user_channel_id: 0,
            share_id: 0,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 1, 1);
        let update = slow_path_orders_update(&window_order(0x2100_0000));

        let (_, orders) = process_slow_path_graphics(&mut processor, &mut image, None, &update).unwrap();
        assert!(orders.is_none());

        let (_, orders) =
            process_slow_path_graphics(&mut processor, &mut image, Some(WindowSupportLevel::Supported), &update)
                .unwrap();
        assert_eq!(orders, Some(vec![deleted_window_order()]));
    }

    fn deleted_window_order() -> WindowingOrder {
        WindowingOrder::Window(ironrdp_pdu::window::WindowOrder {
            window_id: 7,
            is_new: false,
            body: ironrdp_pdu::window::WindowOrderBody::Deleted,
        })
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.4
    #[test]
    fn fast_path_windowing_orders_are_decoded_for_forwarding() {
        let order = window_order(0x2100_0000);
        let mut update = Vec::new();
        update.extend_from_slice(&1u16.to_le_bytes());
        update.extend_from_slice(&order);

        let orders = process_fast_path_windowing_orders(Some(WindowSupportLevel::Supported), &update)
            .unwrap()
            .unwrap();
        assert_eq!(orders, [deleted_window_order()]);
    }

    // oracle: spec MS-RDPEGDI §2.2.2.2.1.1.2 (controlFlags 0x01 is a primary drawing order, which
    // MS-RDPERP §2.2.1.3.1.1 windowing order framing does not cover)
    #[test]
    fn mixed_orders_updates_forward_the_windowing_prefix_on_both_transports() {
        let mut fast_path_update = 2u16.to_le_bytes().to_vec(); // numberOrders
        fast_path_update.extend_from_slice(&window_order(0x2100_0000));
        fast_path_update.push(0x01); // TS_STANDARD primary drawing order
        let mut slow_path_update = slow_path_orders_update(&window_order(0x2100_0000));
        slow_path_update[4] = 2; // numberOrders
        slow_path_update.push(0x01);
        let mut processor = fast_path::ProcessorBuilder {
            io_channel_id: 0,
            user_channel_id: 0,
            share_id: 0,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 1, 1);

        let fast_path_orders =
            process_fast_path_windowing_orders(Some(WindowSupportLevel::Supported), &fast_path_update).unwrap();
        let (_, slow_path_orders) = process_slow_path_graphics(
            &mut processor,
            &mut image,
            Some(WindowSupportLevel::Supported),
            &slow_path_update,
        )
        .unwrap();

        assert_eq!(fast_path_orders, Some(vec![deleted_window_order()]));
        assert_eq!(slow_path_orders, Some(vec![deleted_window_order()]));
    }

    // oracle: spec MS-RDPERP §2.2.1.1.2
    #[test]
    fn extended_windowing_orders_require_extended_support() {
        let update = slow_path_orders_update(&window_order(0x0101_0000));
        let mut processor = fast_path::ProcessorBuilder {
            io_channel_id: 0,
            user_channel_id: 0,
            share_id: 0,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 1, 1);

        assert!(
            process_slow_path_graphics(&mut processor, &mut image, Some(WindowSupportLevel::Supported), &update)
                .is_err()
        );
        assert!(
            process_slow_path_graphics(
                &mut processor,
                &mut image,
                Some(WindowSupportLevel::SupportedEx),
                &update
            )
            .is_ok()
        );
    }

    #[test]
    fn prepared_dvc_batches_preserve_channel_and_unframed_messages() {
        let mut stage = active_stage_with_ready_dvcs();

        let resize = stage.prepare_resize(1024, 768, None, None).unwrap().unwrap();
        assert_prepared_batch(&resize, 1);

        let touch = stage
            .prepare_rdpei_touch(TouchEventPdu::new(0, Vec::new()))
            .unwrap()
            .unwrap();
        assert_prepared_batch(&touch, 2);

        let dismiss = stage.prepare_rdpei_dismiss_hovering(3).unwrap().unwrap();
        assert_prepared_batch(&dismiss, 2);

        let pen = stage
            .prepare_rdpei_pen(PenEventPdu::new(0, Vec::new()))
            .unwrap()
            .unwrap();
        assert_prepared_batch(&pen, 2);
    }

    #[test]
    fn monitor_layouts_are_prepared_once_capabilities_are_received() {
        let mut stage = active_stage_with_ready_dvcs();
        assert_eq!(
            stage.display_control_capabilities(),
            Some(DisplayControlCapabilities::new(1, 3840, 2400).unwrap())
        );

        let layout = DisplayControlMonitorLayout::new(&[
            MonitorLayoutEntry::new_primary(1920, 1080).unwrap(),
            MonitorLayoutEntry::new_secondary(1920, 1080)
                .unwrap()
                .with_position(1920, 0)
                .unwrap(),
        ])
        .unwrap();
        let batch = stage.prepare_monitor_layout(&layout).unwrap().unwrap();
        assert_prepared_batch(&batch, 1);
        let expected = stage.encode_dvc_messages(batch.into_messages()).unwrap();
        assert_eq!(stage.encode_monitor_layout(&layout).unwrap().unwrap(), expected);
    }

    #[test]
    fn tcp_wrappers_encode_prepared_dvc_batches() {
        let mut stage = active_stage_with_ready_dvcs();

        let resize = stage.prepare_resize(1024, 768, None, None).unwrap().unwrap();
        let expected_resize = stage.encode_dvc_messages(resize.into_messages()).unwrap();
        assert_eq!(
            stage.encode_resize(1024, 768, None, None).unwrap().unwrap(),
            expected_resize
        );

        let touch = stage
            .prepare_rdpei_touch(TouchEventPdu::new(0, Vec::new()))
            .unwrap()
            .unwrap();
        let expected_touch = stage.encode_dvc_messages(touch.into_messages()).unwrap();
        assert_eq!(
            stage
                .encode_rdpei_touch(TouchEventPdu::new(0, Vec::new()))
                .unwrap()
                .unwrap(),
            expected_touch
        );

        let dismiss = stage.prepare_rdpei_dismiss_hovering(3).unwrap().unwrap();
        let expected_dismiss = stage.encode_dvc_messages(dismiss.into_messages()).unwrap();
        assert_eq!(
            stage.encode_rdpei_dismiss_hovering(3).unwrap().unwrap(),
            expected_dismiss
        );

        let pen = stage
            .prepare_rdpei_pen(PenEventPdu::new(0, Vec::new()))
            .unwrap()
            .unwrap();
        let expected_pen = stage.encode_dvc_messages(pen.into_messages()).unwrap();
        assert_eq!(
            stage
                .encode_rdpei_pen(PenEventPdu::new(0, Vec::new()))
                .unwrap()
                .unwrap(),
            expected_pen
        );
    }

    #[test]
    fn active_stage_exposes_and_validates_soft_sync_routing() {
        let mut stage = active_stage_with_ready_dvcs();
        stage.enable_reliable_udp_dvc_tunnel().unwrap();
        stage.disable_reliable_udp_dvc_tunnel().unwrap();

        let soft_sync = DrdynvcServerPdu::SoftSyncRequest(SoftSyncRequestPdu::new(vec![SoftSyncChannelList::new(
            SoftSyncTunnelType::RELIABLE_UDP,
            vec![1, 2],
        )]));
        let payload = encode_vec(&soft_sync).unwrap();
        assert!(
            stage
                .get_svc_processor_mut::<DrdynvcClient>()
                .unwrap()
                .process(&payload)
                .is_err()
        );
        assert!(!stage.reliable_udp_dvc_tunnel_in_use());
        assert_eq!(stage.dvc_tunnel_for_channel(2), None);

        stage.enable_reliable_udp_dvc_tunnel().unwrap();
        process_drdynvc_pdu(stage.get_svc_processor_mut::<DrdynvcClient>().unwrap(), soft_sync);

        assert_eq!(stage.dvc_tunnel_for_channel(2), Some(SoftSyncTunnelType::RELIABLE_UDP));
        assert!(stage.reliable_udp_dvc_tunnel_in_use());
        assert!(stage.encode_resize(1024, 768, None, None).unwrap().is_err());
        assert!(
            stage
                .encode_rdpei_touch(TouchEventPdu::new(0, Vec::new()))
                .unwrap()
                .is_err()
        );
        assert!(stage.encode_rdpei_dismiss_hovering(3).unwrap().is_err());
        assert!(
            stage
                .encode_rdpei_pen(PenEventPdu::new(0, Vec::new()))
                .unwrap()
                .is_err()
        );

        let rdpei_ready = encode_vec(&RdpeiPdu::ScReady(ScReadyPdu::new(RdpInputProtocolVersion::V200))).unwrap();
        let tunnel_data = encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            2,
            rdpei_ready,
        ))))
        .unwrap();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 4, 4);
        assert!(
            stage
                .process_dvc_tunnel(&mut image, SoftSyncTunnelType::LOSSY_UDP, &tunnel_data)
                .is_err()
        );

        let (response, outputs) = stage
            .process_dvc_tunnel(&mut image, SoftSyncTunnelType::RELIABLE_UDP, &tunnel_data)
            .unwrap();
        assert_prepared_batch(&response, 2);
        assert!(outputs.is_empty());

        // The tunnel stays in use after the server closes every channel routed to it.
        for channel_id in [1, 2] {
            process_drdynvc_pdu(
                stage.get_svc_processor_mut::<DrdynvcClient>().unwrap(),
                DrdynvcServerPdu::Close(ClosePdu::new(channel_id)),
            );
        }
        assert_eq!(stage.dvc_tunnel_for_channel(2), None);
        assert!(stage.reliable_udp_dvc_tunnel_in_use());
    }

    fn active_stage_with_ready_dvcs() -> ActiveStage {
        let mut drdynvc = DrdynvcClient::new()
            .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())))
            .with_dynamic_channel(RdpeiClient::default());

        process_drdynvc_pdu(
            &mut drdynvc,
            DrdynvcServerPdu::Create(CreateRequestPdu::new(
                1,
                ironrdp_displaycontrol::CHANNEL_NAME.to_owned(),
            )),
        );
        process_drdynvc_pdu(
            &mut drdynvc,
            DrdynvcServerPdu::Create(CreateRequestPdu::new(2, ironrdp_rdpei::CHANNEL_NAME.to_owned())),
        );

        let display_caps = DisplayControlPdu::Caps(DisplayControlCapabilities::new(1, 3840, 2400).unwrap());
        process_drdynvc_pdu(
            &mut drdynvc,
            DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                1,
                encode_vec(&display_caps).unwrap(),
            ))),
        );
        process_drdynvc_pdu(
            &mut drdynvc,
            DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                2,
                encode_vec(&RdpeiPdu::ScReady(ScReadyPdu::new(RdpInputProtocolVersion::V200))).unwrap(),
            ))),
        );

        let mut static_channels = StaticChannelSet::new();
        assert!(static_channels.insert(drdynvc).is_none());
        assert!(
            static_channels
                .attach_channel_id(TypeId::of::<DrdynvcClient>(), 1004)
                .is_none()
        );

        ActiveStageBuilder {
            static_channels,
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
            security: None,
        }
        .build()
    }

    fn process_drdynvc_pdu(client: &mut DrdynvcClient, pdu: DrdynvcServerPdu) {
        let payload = encode_vec(&pdu).unwrap();
        client.process(&payload).unwrap();
    }

    fn assert_prepared_batch(batch: &DvcMessageBatch, expected_channel_id: u32) {
        assert_eq!(batch.channel_id(), expected_channel_id);
        assert!(!batch.messages().is_empty());
        assert!(
            batch
                .messages()
                .iter()
                .all(|message| !message.encode_unframed_pdu().unwrap().is_empty())
        );
    }
}
