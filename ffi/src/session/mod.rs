pub mod image;

fn ensure_native_audio_attached(
    attached: Option<&std::sync::Arc<crate::audio::AudioShared>>,
    audio: &std::sync::Arc<crate::audio::AudioShared>,
) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
    if attached.is_some_and(|attached| std::sync::Arc::ptr_eq(attached, audio)) {
        Ok(())
    } else {
        Err("native audio belongs to another connection".into())
    }
}

/// Encodes windowing orders as a complete slow-path Orders update ([MS-RDPBCGR] 2.2.9.1.1.3.1
/// Slow-Path Graphics Update carrying an [MS-RDPEGDI] 2.2.2.1 Orders Update), the byte form this
/// API exposed before orders were decoded.
///
/// Orders the session decoded always encode; see
/// [`encode_slow_path_windowing_orders_update`](ironrdp::pdu::window::encode_slow_path_windowing_orders_update).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn encode_slow_path_orders_update(
    orders: &[ironrdp::pdu::window::WindowingOrder],
) -> ironrdp::core::EncodeResult<Vec<u8>> {
    let mut update = vec![0; ironrdp::pdu::window::slow_path_windowing_orders_update_size(orders)];
    ironrdp::pdu::window::encode_slow_path_windowing_orders_update(
        orders,
        &mut ironrdp::core::WriteCursor::new(&mut update),
    )?;
    Ok(update)
}

#[diplomat::bridge]
pub mod ffi {
    use std::collections::VecDeque;

    use super::image::ffi::DecodedImage;
    use crate::audio::ffi::NativeAudio;
    use crate::clipboard::message::ffi::{
        ClipboardFormatId, ClipboardFormatIterator, ClipboardMessage, FormatDataResponse,
    };
    use crate::connector::activation::ffi::ConnectionActivationSequence;
    use crate::connector::config::ffi::DesktopSize;
    use crate::connector::result::ffi::ConnectionResult;
    use crate::dvc::direct_channel::{DirectDvcChannelProcessor, DirectDvcMessage};
    use crate::dvc::dvc_pipe_proxy_message_queue::ffi::DvcPipeProxyMessage;
    use crate::error::ffi::IronRdpError;
    use crate::error::{IncorrectEnumTypeError, ValueConsumedError};
    use crate::graphics::ffi::DecodedPointer;
    use crate::input::ffi::{PenFrameBuilder, TouchFrameBuilder};
    use crate::pdu::ffi::{Action, FastPathInputEventIterator, InclusiveRectangle};
    use crate::utils::ffi::{Position, VecU8};

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ActiveStage(
        pub(crate) ironrdp::session::ActiveStage,
        pub(crate) ironrdp::connector::connection_activation::ConnectionActivationFactory,
        pub(crate) Option<std::sync::Arc<crate::audio::AudioShared>>,
    );

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct ActiveStageOutput(pub ironrdp::session::ActiveStageOutput);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ActiveStageOutputIterator(pub VecDeque<ironrdp::session::ActiveStageOutput>);

    #[diplomat::opaque_mut]
    pub struct MonitorLayoutIterator(pub VecDeque<ironrdp::pdu::gcc::Monitor>);

    #[diplomat::opaque]
    pub struct MonitorLayoutEntry(pub ironrdp::pdu::gcc::Monitor);

    /// What the MS-RDPEI channel accepts.
    pub struct RdpeiInputState {
        /// The channel negotiated touch input.
        pub touch: bool,
        /// The channel negotiated pen input.
        pub pen: bool,
        /// Up to four pens may be injected at once.
        pub multipen: bool,
        /// The server paused input transmission; pending frames are held until it resumes.
        pub suspended: bool,
    }

    impl ActiveStageOutputIterator {
        pub fn len(&self) -> usize {
            self.0.len()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub fn next(&mut self) -> Option<Box<ActiveStageOutput>> {
            self.0.pop_front().map(ActiveStageOutput).map(Box::new)
        }
    }

    impl MonitorLayoutIterator {
        pub fn len(&self) -> usize {
            self.0.len()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub fn next(&mut self) -> Option<Box<MonitorLayoutEntry>> {
            self.0.pop_front().map(MonitorLayoutEntry).map(Box::new)
        }
    }

    impl MonitorLayoutEntry {
        #[diplomat::attr(auto, getter = "left")]
        pub fn get_left(&self) -> i32 {
            self.0.left
        }

        #[diplomat::attr(auto, getter = "top")]
        pub fn get_top(&self) -> i32 {
            self.0.top
        }

        #[diplomat::attr(auto, getter = "right")]
        pub fn get_right(&self) -> i32 {
            self.0.right
        }

        #[diplomat::attr(auto, getter = "bottom")]
        pub fn get_bottom(&self) -> i32 {
            self.0.bottom
        }

        pub fn is_primary(&self) -> bool {
            self.0.flags.contains(ironrdp::pdu::gcc::MonitorFlags::PRIMARY)
        }
    }

    impl ActiveStage {
        fn validate_direct_dvc_endpoint(&self, channel_id: u32, endpoint_id: u64) -> Result<(), Box<IronRdpError>> {
            let Some(channel) = self.0.get_dvc_by_channel_id::<DirectDvcChannelProcessor>(channel_id) else {
                return Err("direct DVC channel is not open".into());
            };
            if !channel.processor().is_active_endpoint(endpoint_id) {
                return Err("direct DVC endpoint is no longer active".into());
            }
            if self.0.dvc_tunnel_for_channel(channel_id).is_some() {
                return Err("direct DVC channel is routed through a multitransport tunnel".into());
            }
            Ok(())
        }

        pub fn new(connection_result: &mut ConnectionResult) -> Result<Box<Self>, Box<IronRdpError>> {
            let audio = connection_result.1.take();
            let connection_result = connection_result
                .0
                .take()
                .ok_or_else(|| ValueConsumedError::for_item("connection_result"))?;

            // Retain the factory to drive the Deactivation-Reactivation Sequence.
            let activation_factory = connection_result.activation_factory;

            let window_support_level = connection_result.window_support_level;
            let mut stage = ironrdp::session::ActiveStageBuilder {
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
            stage.set_window_support_level(window_support_level);

            Ok(Box::new(ActiveStage(stage, activation_factory, audio)))
        }

        /// Produces a fresh connection activation sequence to drive the Deactivation-Reactivation
        /// Sequence.
        ///
        /// Call this upon receiving a [`ActiveStageOutputType::DeactivateAll`] output, drive the
        /// returned sequence until it is finalized, then discard it.
        pub fn create_connection_activation(&self) -> Box<ConnectionActivationSequence> {
            Box::new(ConnectionActivationSequence(Box::new(self.1.create())))
        }

        pub fn process(
            &mut self,
            image: &mut DecodedImage,
            action: &Action,
            payload: &[u8],
        ) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            // The .NET host calls this right after reading each frame, so the call time stands in
            // for the arrival time.
            let mut outputs = self
                .0
                .process(&mut image.0, action.0, payload, Some(crate::utils::monotonic_now()))?;
            // After DeactivateAll the frame would carry pre-reactivation channel IDs; after
            // Terminate there is no session left. The next poll flushes them instead.
            let session_continues = !outputs.iter().any(|output| {
                matches!(
                    output,
                    ironrdp::session::ActiveStageOutput::DeactivateAll
                        | ironrdp::session::ActiveStageOutput::Terminate(_)
                )
            });
            if session_continues {
                outputs.extend(self.poll_rdpdr_deferred_output()?);
            }
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// Collects RDPDR completions that finished asynchronously (e.g. smartcard waits).
        ///
        /// [`Self::process`] already collects them after each frame. Also call this on a short
        /// timer (e.g. every 50 ms) so that they reach the server while it sends no frames. Do
        /// not call it concurrently with other methods of this `ActiveStage`.
        pub fn poll_rdpdr_deferred(&mut self) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            let outputs = self.poll_rdpdr_deferred_output()?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// Drains captured audio and audio channel closures into transport frames.
        pub fn poll_audio(&mut self, audio: &NativeAudio) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            super::ensure_native_audio_attached(self.2.as_ref(), &audio.0)?;
            let outputs = crate::audio::poll_audio(&mut self.0, &audio.0)?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// Stops native playback and capture for this connection.
        pub fn stop_audio(&mut self, audio: &NativeAudio) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            super::ensure_native_audio_attached(self.2.as_ref(), &audio.0)?;
            let outputs = crate::audio::stop_audio(&mut self.0, &audio.0)?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        pub fn process_fastpath_input(
            &mut self,
            image: &mut DecodedImage,
            fastpath_input: &FastPathInputEventIterator,
        ) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            Ok(self
                .0
                .process_fastpath_input(&mut image.0, &fastpath_input.0)
                .map(|outputs| Box::new(ActiveStageOutputIterator(outputs.into())))?)
        }

        pub fn initiate_clipboard_copy(
            &mut self,
            formats: &ClipboardFormatIterator,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let formats = formats.0.clone();
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.initiate_copy(&formats)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        pub fn initiate_clipboard_paste(
            &mut self,
            format_id: &ClipboardFormatId,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let format_id = format_id.0;
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.initiate_paste(format_id)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        pub fn submit_clipboard_format_data(
            &mut self,
            format_data_response: &mut FormatDataResponse,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let data = format_data_response
                .0
                .take()
                .ok_or_else(|| ValueConsumedError::for_item("format_data_response"))?;
            let clipboard = self
                .0
                .get_svc_processor::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.submit_format_data(data)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        /// Hands any message of the clipboard backend (e.g. `WinCliprdr`) to the clipboard
        /// channel, file transfer messages included, and returns the frame to send.
        ///
        /// The frame is empty when there is nothing to send. A backend `Error` message is
        /// returned as an error. Errors only concern that message: the session can go on.
        pub fn submit_clipboard_message(
            &mut self,
            message: &ClipboardMessage,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            use ironrdp::cliprdr::backend::ClipboardMessage as Message;

            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = match &message.0 {
                Message::SendInitiateCopy(formats) => clipboard.initiate_copy(formats)?,
                Message::SendInitiateFileCopy(files) => clipboard.initiate_file_copy(files.clone())?,
                Message::SendFormatData(response) => clipboard.submit_format_data(response.clone())?,
                Message::SendInitiatePaste(format) => clipboard.initiate_paste(*format)?,
                Message::SendFileContentsRequest(request) => clipboard.request_file_contents(request.clone())?,
                Message::SendFileContentsResponse(response) => clipboard.submit_file_contents(response.clone())?,
                Message::Error(error) => {
                    let error: &dyn ironrdp::cliprdr::backend::ClipboardError = error.as_ref();
                    return Err(error.into());
                }
            };

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        /// Expires clipboard locks and file transfers that timed out, returning the frame to send
        /// (empty when there is nothing to send).
        ///
        /// Call it every few seconds while file transfer is enabled on the clipboard backend.
        pub fn drive_clipboard_timeouts(&mut self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.drive_timeouts()?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        pub fn send_dvc_pipe_proxy_message(
            &mut self,
            message: &mut DvcPipeProxyMessage,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let messages = core::mem::take(&mut message.0.1);

            if messages.is_empty() {
                return Err("no dvc messages to send (message sent twice?)".into());
            }

            let frame = self.0.encode_dvc_messages(messages)?;
            Ok(Box::new(VecU8(frame)))
        }

        /// Encodes `data` in a DYNVC_DATA PDU ([MS-RDPEDYC] section 2.2.3.2, "DVC Data (DYNVC_DATA)").
        ///
        /// Rejects an inactive endpoint or a channel moved to a multitransport tunnel.
        /// The endpoint is checked during encoding.
        /// Serialize inbound processing, encoding, and transport writes, and write this frame before processing a later close or reopen.
        ///
        /// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/11402a8d-7ad8-49a7-a7d4-1458b7ac3fea
        pub fn send_direct_dvc_data(
            &mut self,
            channel_id: u32,
            endpoint_id: u64,
            data: &[u8],
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            self.validate_direct_dvc_endpoint(channel_id, endpoint_id)?;

            let messages = ironrdp::dvc::encode_dvc_messages(
                channel_id,
                vec![Box::new(DirectDvcMessage(data.to_vec()))],
                ironrdp::svc::ChannelFlags::empty(),
            )?;
            let frame = self.0.encode_dvc_messages(messages)?;
            Ok(Box::new(VecU8(frame)))
        }

        /// Encodes a DYNVC_CLOSE PDU ([MS-RDPEDYC] section 2.2.4, "Closing a DVC (DYNVC_CLOSE)").
        ///
        /// Rejects an inactive endpoint, a channel moved to a multitransport tunnel, or a channel that is not open.
        /// The endpoint is checked during encoding.
        /// Serialize inbound processing, encoding, and transport writes, and write this frame before processing a later close or reopen.
        ///
        /// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/c02dfd21-ccbc-4254-985b-3ef6dd115dec
        pub fn close_direct_dvc_channel(
            &mut self,
            channel_id: u32,
            endpoint_id: u64,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            self.validate_direct_dvc_endpoint(channel_id, endpoint_id)?;

            let close = self
                .0
                .get_svc_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                .and_then(|drdynvc| drdynvc.close_channel(channel_id))
                .ok_or("direct DVC channel is not open")?;
            let frame = self.0.encode_dvc_messages(vec![close])?;
            Ok(Box::new(VecU8(frame)))
        }

        pub fn graceful_shutdown(&mut self) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            let outputs = self.0.graceful_shutdown()?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// What the MS-RDPEI channel accepts right now; every field is false until the channel
        /// is attached, open and has exchanged `SC_READY` / `CS_READY`.
        #[diplomat::attr(auto, getter = "rdpei_input_state")]
        pub fn get_rdpei_input_state(&self) -> RdpeiInputState {
            let state = self.0.rdpei_input_state();
            RdpeiInputState {
                touch: state.touch,
                pen: state.pen,
                multipen: state.multipen,
                suspended: state.suspended,
            }
        }

        /// Encodes the oldest frames pending in `touches` as one `RDPINPUT_TOUCH_EVENT_PDU` on the
        /// MS-RDPEI channel and returns the frame to write to the transport.
        ///
        /// Returns `None` when no frame is pending.
        /// One PDU carries at most 32767 frames, so call again while `touches` has pending frames.
        /// Fails, and leaves the frames pending, when the channel is missing, not ready, or suspended
        /// ([MS-RDPEI] 3.3.5.4 "Processing an RDPINPUT_SUSPEND_INPUT_PDU message"), or when the
        /// event cannot be encoded.
        ///
        /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
        pub fn encode_rdpei_touch(
            &mut self,
            touches: &mut TouchFrameBuilder,
        ) -> Result<Option<Box<VecU8>>, Box<IronRdpError>> {
            let state = self.0.rdpei_input_state();
            if !state.touch {
                return Err("RDPEI channel is not ready".into());
            }
            if state.suspended {
                return Err("RDPEI input is suspended".into());
            }

            let Some(event) = touches.take_event() else {
                return Ok(None);
            };

            let Some(encoded) = self.0.encode_rdpei_touch(event.clone()) else {
                touches.restore(event);
                return Err("RDPEI channel is not available".into());
            };

            match encoded {
                Ok(frame) => Ok(Some(Box::new(VecU8(frame)))),
                Err(error) => {
                    touches.restore(event);
                    Err(error.into())
                }
            }
        }

        /// Encodes the oldest frames pending in `pens` as one `RDPINPUT_PEN_EVENT_PDU` on the MS-RDPEI
        /// channel and returns the frame to write to the transport.
        ///
        /// Returns `None` when no frame is pending.
        /// One PDU carries at most 32767 frames, so call again while `pens` has pending frames.
        /// Fails, and leaves the frames pending, when the channel is missing, not ready, did not
        /// negotiate pen input (protocol version 2 or later), or is suspended, or when the event cannot
        /// be encoded.
        pub fn encode_rdpei_pen(
            &mut self,
            pens: &mut PenFrameBuilder,
        ) -> Result<Option<Box<VecU8>>, Box<IronRdpError>> {
            let state = self.0.rdpei_input_state();
            if !state.touch {
                return Err("RDPEI channel is not ready".into());
            }
            if !state.pen {
                return Err("RDPEI pen input is not negotiated".into());
            }
            if state.suspended {
                return Err("RDPEI input is suspended".into());
            }

            let Some(event) = pens.take_event() else {
                return Ok(None);
            };

            let Some(encoded) = self.0.encode_rdpei_pen(event.clone()) else {
                pens.restore(event);
                return Err("RDPEI channel is not available".into());
            };

            match encoded {
                Ok(frame) => Ok(Some(Box::new(VecU8(frame)))),
                Err(error) => {
                    pens.restore(event);
                    Err(error.into())
                }
            }
        }

        /// Encodes an `RDPINPUT_DISMISS_HOVERING_CONTACT_PDU` for the touch contact `contact_id`
        /// ([MS-RDPEI] 2.2.3.6), telling the server to stop tracking a contact that hovers over
        /// the surface.
        ///
        /// Fails when the channel is missing or not ready.
        ///
        /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
        pub fn encode_rdpei_dismiss_hovering(&mut self, contact_id: u8) -> Result<Box<VecU8>, Box<IronRdpError>> {
            if !self.0.rdpei_input_state().touch {
                return Err("RDPEI channel is not ready".into());
            }
            let frame = self
                .0
                .encode_rdpei_dismiss_hovering(contact_id)
                .ok_or("RDPEI channel is not available")??;
            Ok(Box::new(VecU8(frame)))
        }

        /// Reports whether the Display Control Virtual Channel can carry a resize request.
        ///
        /// Check this after each `process` call: it becomes `Ready` once the server's
        /// capabilities PDU is processed, which is when `encoded_resize` starts returning frames.
        #[diplomat::attr(auto, getter = "display_control_state")]
        pub fn get_display_control_state(&self) -> DisplayControlState {
            match self.0.display_control_ready() {
                None => DisplayControlState::Unavailable,
                Some(false) => DisplayControlState::Pending,
                Some(true) => DisplayControlState::Ready,
            }
        }

        /// Returns the capabilities the server sent over the Display Control Virtual Channel,
        /// or `None` while `display_control_state` is not `Ready`.
        #[diplomat::attr(auto, getter = "display_control_capabilities")]
        pub fn get_display_control_capabilities(&self) -> Option<Box<DisplayControlCapabilities>> {
            self.0
                .display_control_capabilities()
                .map(DisplayControlCapabilities)
                .map(Box::new)
        }

        /// Encodes a resize request for the Display Control Virtual Channel.
        ///
        /// Returns `None` while `display_control_state` is not `Ready`.
        pub fn encoded_resize(
            &mut self,
            width: u32,
            height: u32,
        ) -> Result<Option<Box<ActiveStageOutputIterator>>, Box<IronRdpError>> {
            let (width, height) = ironrdp::displaycontrol::pdu::MonitorLayoutEntry::adjust_display_size(width, height);
            Ok(self
                .0
                .encode_resize(width, height, None, Some((width, height)))
                .map(|outputs| {
                    outputs.map(|outputs| {
                        Box::new(ActiveStageOutputIterator(
                            vec![ironrdp::session::ActiveStageOutput::ResponseFrame(outputs)].into(),
                        ))
                    })
                })
                .transpose()?)
        }

        /// Encodes a resize request for the Display Control Virtual Channel with an explicit DPI scale factor
        /// (`100..=500`; values outside that range are ignored).
        ///
        /// Returns `None` while `display_control_state` is not `Ready`.
        pub fn encoded_resize_with_scale(
            &mut self,
            width: u32,
            height: u32,
            scale_factor: u32,
        ) -> Result<Option<Box<ActiveStageOutputIterator>>, Box<IronRdpError>> {
            let (width, height) = ironrdp::displaycontrol::pdu::MonitorLayoutEntry::adjust_display_size(width, height);
            let scale = (100..=500).contains(&scale_factor).then_some(scale_factor);
            Ok(self
                .0
                .encode_resize(width, height, scale, None)
                .map(|outputs| {
                    outputs.map(|outputs| {
                        Box::new(ActiveStageOutputIterator(
                            vec![ironrdp::session::ActiveStageOutput::ResponseFrame(outputs)].into(),
                        ))
                    })
                })
                .transpose()?)
        }

        /// Takes the latest accepted EGFX graphics-output reset size, if any.
        ///
        /// When the Graphics Pipeline (MS-RDPEGFX) is active, Display Control resizes complete via a
        /// graphics output reset rather than a deactivation-reactivation sequence.
        pub fn take_graphics_output_reset(&mut self) -> Option<Box<DesktopSize>> {
            self.0
                .take_graphics_output_reset()
                .map(|(width, height)| Box::new(DesktopSize(ironrdp::connector::DesktopSize { width, height })))
        }

        pub fn set_fastpath_processor(
            &mut self,
            io_channel_id: u16,
            user_channel_id: u16,
            share_id: u32,
            enable_server_pointer: bool,
            pointer_software_rendering: bool,
        ) {
            let static_channel_chunk_size = self.0.static_channel_chunk_size();
            debug_assert!(self.0.reactivate(
                io_channel_id,
                user_channel_id,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ));
        }

        /// Rebuilds active-stage processors for a Deactivation-Reactivation Sequence.
        ///
        /// This retains negotiated bulk compression and applies the refreshed server-pointer state
        /// and static channel chunk size.
        #[expect(
            clippy::too_many_arguments,
            reason = "the C-compatible reactivation entry point exposes the negotiated activation fields"
        )]
        pub fn reactivate(
            &mut self,
            io_channel_id: u16,
            user_channel_id: u16,
            share_id: u32,
            enable_server_pointer: bool,
            pointer_software_rendering: bool,
            static_channel_chunk_size: usize,
            window_support_level: i8,
        ) -> Result<(), Box<IronRdpError>> {
            let window_support_level = match window_support_level {
                -1 => None,
                1 => Some(ironrdp::pdu::rdp::capability_sets::WindowSupportLevel::Supported),
                2 => Some(ironrdp::pdu::rdp::capability_sets::WindowSupportLevel::SupportedEx),
                _ => return Err("invalid Window List support level".into()),
            };
            if !self.0.reactivate(
                io_channel_id,
                user_channel_id,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ) {
                return Err("invalid static channel chunk size".into());
            }
            self.0.set_window_support_level(window_support_level);

            Ok(())
        }

        #[diplomat::attr(auto, setter = "enable_server_pointer")]
        pub fn set_enable_server_pointer(&mut self, enable_server_pointer: bool) {
            self.0.set_enable_server_pointer(enable_server_pointer);
        }

        fn poll_rdpdr_deferred_output(
            &mut self,
        ) -> Result<Vec<ironrdp::session::ActiveStageOutput>, Box<IronRdpError>> {
            let Some(rdpdr) = self.0.get_svc_processor_mut::<ironrdp::rdpdr::Rdpdr>() else {
                return Ok(Vec::new());
            };

            let messages = rdpdr.poll_deferred_messages()?;
            if messages.is_empty() {
                return Ok(Vec::new());
            }

            let frame = self
                .0
                .process_svc_messages_by_name(&ironrdp::rdpdr::Rdpdr::NAME, messages)?;
            Ok(vec![ironrdp::session::ActiveStageOutput::ResponseFrame(frame)])
        }
    }

    /// Whether the Display Control Virtual Channel ([MS-RDPEDISP]) accepts resize requests.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp
    pub enum DisplayControlState {
        /// No Display Control client is configured; see `ClientConnector.with_dynamic_channel_display_control`.
        Unavailable = 0,
        /// The channel is configured but still opening or waiting for the server's capabilities PDU.
        Pending = 1,
        /// The server's capabilities were received; `ActiveStage.encoded_resize` returns frames.
        Ready = 2,
    }

    /// The DISPLAYCONTROL_CAPS_PDU ([MS-RDPEDISP] 2.2.2.1) the server sent.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/8989a211-984e-4ecc-80f3-60694fc4b476
    #[diplomat::opaque]
    pub struct DisplayControlCapabilities(pub ironrdp::displaycontrol::pdu::DisplayControlCapabilities);

    impl DisplayControlCapabilities {
        /// The maximum number of monitors the server accepts in a monitor layout.
        #[diplomat::attr(auto, getter = "max_num_monitors")]
        pub fn get_max_num_monitors(&self) -> u32 {
            self.0.max_num_monitors()
        }

        /// The maximum total area, in square pixels, of a monitor layout.
        #[diplomat::attr(auto, getter = "max_monitor_area")]
        pub fn get_max_monitor_area(&self) -> u64 {
            self.0.max_monitor_area()
        }
    }

    pub enum ActiveStageOutputType {
        ResponseFrame = 0,
        GraphicsUpdate = 1,
        PointerDefault = 2,
        PointerHidden = 3,
        PointerPosition = 4,
        PointerBitmap = 5,
        Terminate = 6,
        DeactivateAll = 7,
        MultitransportRequest = 8,
        /// Auto-detect network characteristics from server.
        /// Use `get_autodetect_network_characteristics()` to retrieve
        /// RTT and bandwidth values for connection quality monitoring.
        AutoDetect = 9,
        SaveSessionInfo = 10,
        AutoReconnectCookie = 11,
        WindowingOrders = 12,
        AutoReconnectFailed = 13,
        MonitorLayout = 14,
        /// RemoteApp window pixels from graphics pipeline surfaces mapped to RAIL windows.
        /// The pixels are not exposed yet: this binding does not enable RemoteApp,
        /// so servers do not map surfaces to windows.
        WindowSurfaceUpdates = 15,
        /// The server sent a Server Redirection PDU; use `get_server_redirection()` to read the target.
        ServerRedirection = 16,
        LogonErrors = 17,
        /// The ID of the remote session, reported with a completed logon.
        /// Use `get_session_id()` to retrieve it.
        SessionId = 18,
        /// The toggle keys that are on in the session.
        /// Use `get_keyboard_indicators()` to retrieve the `ledFlags` value.
        KeyboardIndicators = 19,
        /// The state of the session's Input Method Editor.
        /// Use `get_ime_state()` and `get_ime_conversion_mode()` to retrieve it.
        KeyboardImeStatus = 20,
        /// The server asked for a beep.
        /// Use `get_sound_duration()` and `get_sound_frequency()` to retrieve it.
        PlaySound = 21,
        /// Progress of a broker preparing the session.
        /// Use `get_server_status_code()` to retrieve the status code.
        ServerStatus = 22,
        /// How the server wants the mouse input from now on.
        /// Use `get_relative_mouse_mode()` to retrieve it.
        InputModeChange = 23,
    }

    impl ActiveStageOutput {
        #[diplomat::attr(auto, getter = "enum_type")]
        pub fn get_enum_type(&self) -> ActiveStageOutputType {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ResponseFrame { .. } => ActiveStageOutputType::ResponseFrame,
                ironrdp::session::ActiveStageOutput::GraphicsUpdate { .. } => ActiveStageOutputType::GraphicsUpdate,
                ironrdp::session::ActiveStageOutput::PointerDefault => ActiveStageOutputType::PointerDefault,
                ironrdp::session::ActiveStageOutput::PointerHidden => ActiveStageOutputType::PointerHidden,
                ironrdp::session::ActiveStageOutput::PointerPosition { .. } => ActiveStageOutputType::PointerPosition,
                ironrdp::session::ActiveStageOutput::PointerBitmap { .. } => ActiveStageOutputType::PointerBitmap,
                ironrdp::session::ActiveStageOutput::WindowingOrders(_) => ActiveStageOutputType::WindowingOrders,
                ironrdp::session::ActiveStageOutput::Terminate { .. } => ActiveStageOutputType::Terminate,
                ironrdp::session::ActiveStageOutput::DeactivateAll => ActiveStageOutputType::DeactivateAll,
                ironrdp::session::ActiveStageOutput::MultitransportRequest { .. } => {
                    ActiveStageOutputType::MultitransportRequest
                }
                ironrdp::session::ActiveStageOutput::AutoDetect { .. } => ActiveStageOutputType::AutoDetect,
                ironrdp::session::ActiveStageOutput::SaveSessionInfo { .. } => ActiveStageOutputType::SaveSessionInfo,
                ironrdp::session::ActiveStageOutput::AutoReconnectCookie { .. } => {
                    ActiveStageOutputType::AutoReconnectCookie
                }
                ironrdp::session::ActiveStageOutput::AutoReconnectFailed => ActiveStageOutputType::AutoReconnectFailed,
                ironrdp::session::ActiveStageOutput::MonitorLayout(_) => ActiveStageOutputType::MonitorLayout,
                ironrdp::session::ActiveStageOutput::WindowSurfaceUpdates(_) => {
                    ActiveStageOutputType::WindowSurfaceUpdates
                }
                ironrdp::session::ActiveStageOutput::LogonErrors(_) => ActiveStageOutputType::LogonErrors,
                ironrdp::session::ActiveStageOutput::SessionId(_) => ActiveStageOutputType::SessionId,
                ironrdp::session::ActiveStageOutput::ServerRedirection(_) => ActiveStageOutputType::ServerRedirection,
                ironrdp::session::ActiveStageOutput::KeyboardIndicators(_) => ActiveStageOutputType::KeyboardIndicators,
                ironrdp::session::ActiveStageOutput::KeyboardImeStatus(_) => ActiveStageOutputType::KeyboardImeStatus,
                ironrdp::session::ActiveStageOutput::PlaySound(_) => ActiveStageOutputType::PlaySound,
                ironrdp::session::ActiveStageOutput::ServerStatus(_) => ActiveStageOutputType::ServerStatus,
                ironrdp::session::ActiveStageOutput::InputModeChange(_) => ActiveStageOutputType::InputModeChange,
            }
        }

        #[diplomat::attr(auto, getter = "response_frame")]
        pub fn get_response_frame(&self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ResponseFrame(frame) => Ok(Box::new(VecU8(frame.clone()))),
                _ => Err(IncorrectEnumTypeError::on_variant("ResponseFrame")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "graphics_update")]
        pub fn get_graphics_update(&self) -> Result<Box<InclusiveRectangle>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::GraphicsUpdate(rect) => {
                    Ok(Box::new(InclusiveRectangle(rect.clone())))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("GraphicsUpdate")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "pointer_position")]
        pub fn get_pointer_position(&self) -> Result<Position, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PointerPosition { x, y } => Ok(Position { x: *x, y: *y }),
                _ => Err(IncorrectEnumTypeError::on_variant("PointerPosition")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "pointer_bitmap")]
        pub fn get_pointer_bitmap(&self) -> Result<Box<DecodedPointer>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PointerBitmap(decoded_pointer) => {
                    Ok(DecodedPointer(std::sync::Arc::clone(decoded_pointer)))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("PointerBitmap")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
            .map(Box::new)
        }

        #[diplomat::attr(auto, getter = "windowing_orders")]
        pub fn get_windowing_orders(&self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::WindowingOrders(orders) => {
                    let update = super::encode_slow_path_orders_update(orders)?;
                    Ok(Box::new(VecU8(update)))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("WindowingOrders")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "monitor_layout")]
        pub fn get_monitor_layout(&self) -> Result<Box<MonitorLayoutIterator>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::MonitorLayout(monitors) => {
                    Ok(Box::new(MonitorLayoutIterator(monitors.clone().into())))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("MonitorLayout")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "session_id")]
        pub fn get_session_id(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::SessionId(session_id) => Ok(*session_id),
                _ => Err(IncorrectEnumTypeError::on_variant("SessionId")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// The `ledFlags` of a Set Keyboard Indicators PDU: scroll lock 0x1, num lock 0x2,
        /// caps lock 0x4 and kana lock 0x8.
        #[diplomat::attr(auto, getter = "keyboard_indicators")]
        pub fn get_keyboard_indicators(&self) -> Result<u16, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::KeyboardIndicators(indicators) => Ok(indicators.bits()),
                _ => Err(IncorrectEnumTypeError::on_variant("KeyboardIndicators")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// `IME_STATE_CLOSED` (0) or `IME_STATE_OPEN` (1).
        #[diplomat::attr(auto, getter = "ime_state")]
        pub fn get_ime_state(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::KeyboardImeStatus(status) => Ok(status.ime_state),
                _ => Err(IncorrectEnumTypeError::on_variant("KeyboardImeStatus")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// The IME conversion mode flags (`IME_CMODE_*`).
        #[diplomat::attr(auto, getter = "ime_conversion_mode")]
        pub fn get_ime_conversion_mode(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::KeyboardImeStatus(status) => Ok(status.ime_conv_mode),
                _ => Err(IncorrectEnumTypeError::on_variant("KeyboardImeStatus")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// The beep duration in milliseconds.
        #[diplomat::attr(auto, getter = "sound_duration")]
        pub fn get_sound_duration(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PlaySound(sound) => Ok(sound.duration),
                _ => Err(IncorrectEnumTypeError::on_variant("PlaySound")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// The beep frequency in hertz.
        #[diplomat::attr(auto, getter = "sound_frequency")]
        pub fn get_sound_frequency(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PlaySound(sound) => Ok(sound.frequency),
                _ => Err(IncorrectEnumTypeError::on_variant("PlaySound")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// The `statusCode` of a Status Info PDU (MS-RDPBCGR 2.2.5.2).
        #[diplomat::attr(auto, getter = "server_status_code")]
        pub fn get_server_status_code(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ServerStatus(status) => Ok(status.0),
                _ => Err(IncorrectEnumTypeError::on_variant("ServerStatus")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// Whether the server takes the movements of the mouse instead of its positions, from an Input Mode Change PDU.
        #[diplomat::attr(auto, getter = "relative_mouse_mode")]
        pub fn get_relative_mouse_mode(&self) -> Result<bool, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::InputModeChange(mode) => {
                    Ok(mode.contains(ironrdp::pdu::rdp::server_notifications::InputMode::RELATIVE_MOUSE))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("InputModeChange")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "server_redirection")]
        pub fn get_server_redirection(
            &self,
        ) -> Result<Box<crate::connector::result::ffi::ServerRedirection>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ServerRedirection(redirection) => Ok(Box::new(
                    crate::connector::result::ffi::ServerRedirection(redirection.as_ref().clone()),
                )),
                _ => Err(IncorrectEnumTypeError::on_variant("ServerRedirection")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "terminate")]
        pub fn get_terminate(&self) -> Result<Box<GracefulDisconnectReason>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::Terminate(reason) => Ok(GracefulDisconnectReason(reason.clone())),
                _ => Err(IncorrectEnumTypeError::on_variant("Terminate")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
            .map(Box::new)
        }

        /// Returns the multitransport request ID and requested protocol.
        ///
        /// The security cookie is intentionally not exposed — it is sensitive
        /// and only needed internally for transport binding.
        #[expect(
            clippy::as_conversions,
            reason = "RequestedProtocol is #[repr(u16)], cast is lossless"
        )]
        #[diplomat::attr(auto, getter = "multitransport_request")]
        pub fn get_multitransport_request(&self) -> Result<MultitransportRequest, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::MultitransportRequest(pdu) => Ok(MultitransportRequest {
                    request_id: pdu.request_id,
                    requested_protocol: pdu.requested_protocol as u16,
                }),
                _ => Err(IncorrectEnumTypeError::on_variant("MultitransportRequest")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// Connection quality signals from the server's auto-detect mechanism.
        /// Returns RTT and bandwidth measurements for health monitoring.
        /// These values will feed into FramePacingFeedback when the
        /// library-level health observer traits from #1158 land.
        #[diplomat::attr(auto, getter = "autodetect_network_characteristics")]
        pub fn get_autodetect_network_characteristics(&self) -> Result<NetworkCharacteristics, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::AutoDetect(
                    ironrdp::pdu::rdp::autodetect::AutoDetectRequest::NetworkCharacteristicsResult {
                        base_rtt_ms,
                        bandwidth_kbps,
                        average_rtt_ms,
                        ..
                    },
                ) => Ok(NetworkCharacteristics {
                    base_rtt_ms: base_rtt_ms.unwrap_or(0),
                    has_base_rtt: base_rtt_ms.is_some(),
                    average_rtt_ms: *average_rtt_ms,
                    bandwidth_kbps: bandwidth_kbps.unwrap_or(0),
                    has_bandwidth: bandwidth_kbps.is_some(),
                }),
                _ => Err(IncorrectEnumTypeError::on_variant("AutoDetect")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }
    }

    /// Connection quality measurements from server auto-detect (MS-RDPBCGR 2.2.14).
    pub struct NetworkCharacteristics {
        /// Lowest detected round-trip time in milliseconds.
        /// Only valid when `has_base_rtt` is true.
        pub base_rtt_ms: u32,
        pub has_base_rtt: bool,
        /// Current average round-trip time in milliseconds.
        pub average_rtt_ms: u32,
        /// Estimated bandwidth in kilobits per second.
        /// Only valid when `has_bandwidth` is true.
        pub bandwidth_kbps: u32,
        pub has_bandwidth: bool,
    }

    pub struct MultitransportRequest {
        pub request_id: u32,
        pub requested_protocol: u16,
    }

    #[diplomat::opaque]
    pub struct GracefulDisconnectReason(pub ironrdp::session::GracefulDisconnectReason);
}

impl Drop for ffi::ActiveStage {
    fn drop(&mut self) {
        if let Some(audio) = self.2.as_ref()
            && crate::audio::stop_audio(&mut self.0, audio).is_err()
        {
            tracing::warn!("Failed to stop native audio while dropping active stage");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use ironrdp::pdu::gcc::{Monitor, MonitorFlags};

    use super::ffi::{ActiveStageOutput, ActiveStageOutputIterator, ActiveStageOutputType};
    use crate::error::ffi::IronRdpErrorKind;

    #[test]
    fn active_stage_output_iterator_preserves_response_frame_order() {
        let mut iterator = ActiveStageOutputIterator(VecDeque::from([
            ironrdp::session::ActiveStageOutput::ResponseFrame(vec![1]),
            ironrdp::session::ActiveStageOutput::ResponseFrame(vec![2]),
        ]));

        let first = iterator.next().unwrap();
        let ironrdp::session::ActiveStageOutput::ResponseFrame(first) = &first.0 else {
            panic!("expected a response frame");
        };
        assert_eq!(first, &[1]);

        let second = iterator.next().unwrap();
        let ironrdp::session::ActiveStageOutput::ResponseFrame(second) = &second.0 else {
            panic!("expected a response frame");
        };
        assert_eq!(second, &[2]);

        assert!(iterator.next().is_none());
    }

    // oracle: spec MS-RDPERP §2.2.1.3.2.2.1 (Version 1 is not a valid notification icon version);
    // the kind comes from `From<EncodeError> for Box<IronRdpError>` in ffi/src/error.rs
    #[test]
    fn windowing_orders_that_cannot_be_encoded_report_an_error() {
        use ironrdp::pdu::window::{NotifyIconOrder, NotifyIconState, WindowingOrder};

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::WindowingOrders(vec![
            WindowingOrder::NotifyIcon(NotifyIconOrder {
                window_id: 7,
                notify_icon_id: 1,
                is_new: false,
                state: Some(Box::new(NotifyIconState {
                    version: Some(1),
                    ..NotifyIconState::default()
                })),
            }),
        ]));

        let Err(error) = output.get_windowing_orders() else {
            panic!("invalid windowing orders should fail to encode");
        };
        assert!(matches!(error.get_kind(), IronRdpErrorKind::EncodeError));
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.3.1, MS-RDPEGDI §2.2.2.1 and MS-RDPERP §2.2.1.3.1.2.4
    #[test]
    fn active_stage_output_exposes_windowing_orders_as_a_slow_path_update() {
        use ironrdp::pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::WindowingOrders(vec![
            WindowingOrder::Window(WindowOrder {
                window_id: 7,
                is_new: false,
                body: WindowOrderBody::Deleted,
            }),
        ]));

        let Ok(update) = output.get_windowing_orders() else {
            panic!("windowing orders should be accessible");
        };
        assert_eq!(
            update.0,
            [
                0, 0, // updateType: UPDATETYPE_ORDERS
                0, 0, // pad2OctetsA
                1, 0, // numberOrders
                0, 0, // pad2OctetsB
                0x2e, 11, 0, // controlFlags, orderSize
                0, 0, 0, 0x21, // fieldsPresent: WINDOW | DELETED
                7, 0, 0, 0, // WindowId
            ]
        );
    }

    #[test]
    fn active_stage_output_exposes_monitor_layout() {
        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::MonitorLayout(vec![Monitor {
            left: -800,
            top: 0,
            right: -1,
            bottom: 599,
            flags: MonitorFlags::PRIMARY,
        }]));

        assert!(matches!(output.get_enum_type(), ActiveStageOutputType::MonitorLayout));

        let Ok(mut monitors) = output.get_monitor_layout() else {
            panic!("monitor layout should be accessible");
        };
        let monitor = monitors.next().expect("the monitor layout should contain one monitor");
        assert_eq!(monitor.get_left(), -800);
        assert_eq!(monitor.get_top(), 0);
        assert_eq!(monitor.get_right(), -1);
        assert_eq!(monitor.get_bottom(), 599);
        assert!(monitor.is_primary());
        assert!(monitors.next().is_none());
    }

    // oracle: spec MS-RDPBCGR §2.2.8.2.1.1 (ledFlags)
    #[test]
    fn active_stage_output_exposes_keyboard_indicators() {
        use ironrdp::pdu::rdp::server_notifications::KeyboardIndicators;

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::KeyboardIndicators(
            KeyboardIndicators::NUM_LOCK | KeyboardIndicators::CAPS_LOCK,
        ));

        assert!(matches!(
            output.get_enum_type(),
            ActiveStageOutputType::KeyboardIndicators
        ));
        assert_eq!(output.get_keyboard_indicators().ok(), Some(0x0006));
    }

    // oracle: spec MS-RDPBCGR §2.2.8.2.2.1 (imeState, imeConvMode)
    #[test]
    fn active_stage_output_exposes_ime_status() {
        use ironrdp::pdu::rdp::server_notifications::SetKeyboardImeStatusPdu;

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::KeyboardImeStatus(
            SetKeyboardImeStatusPdu {
                unit_id: 0,
                ime_state: 1,
                ime_conv_mode: 0x19,
            },
        ));

        assert!(matches!(
            output.get_enum_type(),
            ActiveStageOutputType::KeyboardImeStatus
        ));
        assert_eq!(output.get_ime_state().ok(), Some(1));
        assert_eq!(output.get_ime_conversion_mode().ok(), Some(0x19));
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.5.1 (duration, frequency)
    #[test]
    fn active_stage_output_exposes_play_sound() {
        use ironrdp::pdu::rdp::server_notifications::PlaySoundPdu;

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::PlaySound(PlaySoundPdu {
            duration: 250,
            frequency: 440,
        }));

        assert!(matches!(output.get_enum_type(), ActiveStageOutputType::PlaySound));
        assert_eq!(output.get_sound_duration().ok(), Some(250));
        assert_eq!(output.get_sound_frequency().ok(), Some(440));
    }

    // oracle: spec MS-RDPBCGR §2.2.5.2 (statusCode)
    #[test]
    fn active_stage_output_exposes_server_status() {
        use ironrdp::pdu::rdp::server_notifications::StatusCode;

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::ServerStatus(StatusCode(0x0403)));

        assert!(matches!(output.get_enum_type(), ActiveStageOutputType::ServerStatus));
        assert_eq!(output.get_server_status_code().ok(), Some(0x0403));
    }

    // oracle: mutant guard against a notification getter reading another output; the kind comes from
    // `From<IncorrectEnumTypeError> for Box<IronRdpError>` in ffi/src/error.rs
    #[test]
    fn notification_getters_reject_other_outputs() {
        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::ResponseFrame(vec![1]));

        let kinds = [
            ("keyboard_indicators", output.get_keyboard_indicators().err()),
            ("ime_state", output.get_ime_state().err()),
            ("ime_conversion_mode", output.get_ime_conversion_mode().err()),
            ("sound_duration", output.get_sound_duration().err()),
            ("sound_frequency", output.get_sound_frequency().err()),
            ("server_status_code", output.get_server_status_code().err()),
        ]
        .map(|(getter, error)| (getter, error.map(|error| error.get_kind())));

        let wrong: Vec<_> = kinds
            .iter()
            .filter(|(_, kind)| !matches!(kind, Some(IronRdpErrorKind::IncorrectEnumType)))
            .collect();
        assert!(wrong.is_empty(), "getters that accepted another output: {wrong:?}");
    }
}
