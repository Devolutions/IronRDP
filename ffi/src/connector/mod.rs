pub mod activation;
pub mod config;
pub mod result;
pub mod state;

#[derive(Default)]
pub(crate) struct RdpdrConfiguration {
    drives: Vec<config::RedirectedDrive>,
    smartcard: bool,
    /// The playback mode the application chose, kept apart from the connector configuration
    /// so the request can be decided again if the first connection step fails.
    /// See the [playback request intent].
    ///
    /// [playback request intent]: https://github.com/Devolutions/IronRDP/blob/master/ffi/src/connector/INTENT.md#playback-request
    playback_choice: Option<ironrdp::connector::AudioPlaybackMode>,
    /// INVARIANT: This is true only while the automatically installed silent RDPSND channel is present.
    compatibility_rdpsnd: bool,
}

impl RdpdrConfiguration {
    #[cfg_attr(
        not(any(windows, target_os = "linux", target_os = "macos")),
        expect(clippy::unused_self, reason = "the drive list is always empty on these platforms")
    )]
    fn create_rdpdr(
        &self,
        computer_name: &str,
        smart_card_device_id: Option<u32>,
    ) -> Result<ironrdp::rdpdr::Rdpdr, Box<crate::error::ffi::IronRdpError>> {
        #[cfg(windows)]
        {
            if smart_card_device_id.is_some_and(|id| self.drives.iter().any(|drive| drive.device_id() == id)) {
                return Err("smartcard device ID conflicts with a redirected drive".into());
            }

            let factory = ironrdp_rdpdr_native::WindowsRdpdrBackendFactory::from_drives(self.drives.clone())
                .map_err(|error| {
                    crate::error::GenericError(anyhow::Error::new(error).context("invalid RDPDR backend configuration"))
                })?
                .with_smartcard(smart_card_device_id.is_some());
            let initial_drives = factory.initial_drives();
            let mut rdpdr = ironrdp::rdpdr::Rdpdr::new(Box::new(factory.build()), computer_name.to_owned());
            if !initial_drives.is_empty() {
                rdpdr = rdpdr.with_drives(Some(initial_drives));
            }
            if let Some(device_id) = smart_card_device_id {
                rdpdr = rdpdr.with_smartcard(device_id);
            }
            Ok(rdpdr)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some((name, root)) = self.drives.first() {
            // The Unix drive backend leaves smartcard calls unanswered,
            // which would hang the server-side WinSCard caller.
            if smart_card_device_id.is_some() {
                return Err("smartcard redirection with a redirected drive is supported only on Windows".into());
            }

            let backend = ironrdp_rdpdr_native::backend::NixRdpdrBackend::new(root.clone());
            // Per the `RedirectedDrive` invariant, this is the only drive, so it takes the first drive ID.
            return Ok(ironrdp::rdpdr::Rdpdr::new(Box::new(backend), computer_name.to_owned())
                .with_drives(Some(vec![(1, name.clone())])));
        }
        #[cfg(not(windows))]
        {
            let backend: Box<dyn ironrdp::rdpdr::RdpdrBackend> = Box::new(ironrdp::rdpdr::NoopRdpdrBackend);
            let mut rdpdr = ironrdp::rdpdr::Rdpdr::new(backend, computer_name.to_owned());
            if let Some(device_id) = smart_card_device_id {
                rdpdr = rdpdr.with_smartcard(device_id);
            }
            Ok(rdpdr)
        }
    }
}

/// Whether `needed` more static channels fit under the protocol limit.
pub(crate) fn has_static_channel_space(channels: &ironrdp::svc::StaticChannelSet, needed: usize) -> bool {
    channels.len() + needed <= ironrdp::svc::MAX_STATIC_CHANNELS
}

fn attach_rdpdr_compatibility_rdpsnd(connector: &mut ironrdp::connector::ClientConnector) {
    connector.attach_static_channel(ironrdp::rdpsnd::client::Rdpsnd::new(Box::new(
        ironrdp::rdpsnd::client::NoopRdpsndBackend,
    )));
}

/// Whether the connector has not sent its first connection PDU yet.
///
/// Audio, RDPDR and dynamic channels are attached only while this holds,
/// because the playback request is decided from them when the connection starts.
fn connection_not_started(connector: &ironrdp::connector::ClientConnector) -> bool {
    matches!(
        connector.state,
        ironrdp::connector::ClientConnectorState::ConnectionInitiationSendRequest
    )
}

/// Fails with `message` once the connector has sent its first connection PDU.
fn ensure_not_started(
    connector: &ironrdp::connector::ClientConnector,
    message: &'static str,
) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
    if connection_not_started(connector) {
        Ok(())
    } else {
        Err(message.into())
    }
}

/// Decides the audio playback request from the channels attached when the connection starts,
/// following the [playback request intent].
///
/// Runs only before the first connection PDU, after which audio, RDPDR and dynamic channels are refused,
/// so the request does not depend on the order in which those channels were attached.
///
/// [playback request intent]: https://github.com/Devolutions/IronRDP/blob/master/ffi/src/connector/INTENT.md#playback-request
fn decide_audio_playback(connector: &mut ironrdp::connector::ClientConnector, rdpdr: &RdpdrConfiguration) {
    use ironrdp::connector::AudioPlaybackMode;

    if !connection_not_started(connector) {
        return;
    }

    let mode = match rdpdr.playback_choice {
        Some(mode @ (AudioPlaybackMode::Server | AudioPlaybackMode::Disabled)) => mode,
        Some(AudioPlaybackMode::Client) | None => {
            // The compatibility channel discards audio, so asking for audio with only that channel would lose it.
            let static_playback = !rdpdr.compatibility_rdpsnd
                && connector
                    .static_channels
                    .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                    .is_some();
            let dynamic_playback = connector
                .get_static_channel_processor::<ironrdp::dvc::DrdynvcClient>()
                .is_some_and(|drdynvc| {
                    crate::audio::has_audio_channel(drdynvc, crate::audio::AudioChannelKind::Playback)
                });
            if static_playback || dynamic_playback {
                AudioPlaybackMode::Client
            } else {
                AudioPlaybackMode::Disabled
            }
        }
    };
    connector.config.audio_playback_mode = Some(mode);
}

#[diplomat::bridge]
pub mod ffi {
    use core::fmt::Write as _;

    use diplomat_runtime::DiplomatWrite;
    use ironrdp::connector::Sequence as _;
    use ironrdp::displaycontrol::client::DisplayControlClient;
    use ironrdp::dvc::DvcClientProcessor;
    use ironrdp::rdpei::RdpeiClient;
    use ironrdp::rdpei::pdu::{CsReadyFlags, RdpInputProtocolVersion};
    use ironrdp_dvc_pipe_proxy::DvcNamedPipeProxy;
    use ironrdp_echo::client::EchoClient;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use tracing::info;

    struct FfiEgfxHandler;
    impl GraphicsPipelineHandler for FfiEgfxHandler {}

    use super::config::ffi::Config;
    use super::result::ffi::Written;
    use super::state::ffi::ClientConnectorState;
    use crate::audio::ffi::NativeAudio;
    use crate::audio::{AudioChannelKind, audio_channel_kind};
    use crate::clipboard::ffi::Cliprdr;
    use crate::credssp::ffi::SspiBackend;
    use crate::dvc::direct_channel::DirectDvcChannelProcessor;
    use crate::dvc::direct_channel::ffi::DirectDvcConfig;
    use crate::dvc::dvc_pipe_proxy_message_queue::DvcPipeProxyMessageInner;
    use crate::dvc::ffi::DvcPipeProxyConfig;
    use crate::error::ValueConsumedError;
    use crate::error::ffi::{IronRdpError, IronRdpErrorKind};
    use crate::pdu::ffi::WriteBuf;
    use crate::utils::monotonic_now;

    #[diplomat::opaque_mut] // We must use Option here, as ClientConnector is not Clone and have functions that consume it
    pub struct ClientConnector(
        pub(crate) Option<ironrdp::connector::ClientConnector>,
        pub(crate) Option<std::sync::Arc<crate::audio::AudioShared>>,
        pub(crate) super::RdpdrConfiguration,
        pub(crate) SspiBackend,
    );

    // Basic Impl for ClientConnector
    impl ClientConnector {
        fn has_direct_dvc_listener(drdynvc: &ironrdp::dvc::DrdynvcClient, channel_name: &str) -> bool {
            drdynvc.has_channel_name_of_type::<DirectDvcChannelProcessor>(channel_name)
        }

        pub fn new(config: &Config, client_addr: &str) -> Result<Box<ClientConnector>, Box<IronRdpError>> {
            let client_addr = client_addr.parse().map_err(|_| IronRdpErrorKind::Generic)?;

            let mut connector = ironrdp::connector::ClientConnector::new(config.connector.clone(), client_addr);
            let mut rdpdr_configuration = super::RdpdrConfiguration {
                drives: config.redirected_drives.clone(),
                playback_choice: config.connector.audio_playback_mode,
                ..Default::default()
            };
            if !rdpdr_configuration.drives.is_empty() {
                // UNTESTED: On Windows, the drive-only shape, without smartcard or audio attachment,
                // is not exercised through RDPDR I/O.
                // `configured_drives_survive_smartcard_then_audio` and `configured_drives_survive_audio_then_smartcard`
                // check read-only enforcement through the same `create_rdpdr` path; extend them if this path diverges.
                let rdpdr = rdpdr_configuration.create_rdpdr(&config.connector.client_name, None)?;
                connector.attach_static_channel(rdpdr);
                super::attach_rdpdr_compatibility_rdpsnd(&mut connector);
                rdpdr_configuration.compatibility_rdpsnd = true;
            }

            Ok(Box::new(ClientConnector(
                Some(connector),
                None,
                rdpdr_configuration,
                crate::credssp::default_sspi_backend(),
            )))
        }

        /// Selects the implementation of the security packages that CredSSP authenticates with.
        ///
        /// Defaults to [`SspiBackend::Windows`] in Windows builds with the `native-sspi` feature, and to
        /// [`SspiBackend::Sspi`] otherwise.
        pub fn set_sspi_backend(&mut self, backend: SspiBackend) -> Result<(), Box<IronRdpError>> {
            if backend == SspiBackend::Windows && !cfg!(all(windows, feature = "native-sspi")) {
                return Err(crate::credssp::windows_sspi_unavailable().into());
            }
            self.3 = backend;
            Ok(())
        }

        // FIXME: Naming: since this is not a builder pattern, use "attach"?
        // FIXME: We need to create opaque for ironrdp::svc::StaticChannelSet
        /// Must use
        pub fn with_static_channel_rdp_snd(&mut self) -> Result<(), Box<IronRdpError>> {
            use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};

            if self.1.as_ref().is_some_and(|audio| audio.has_playback()) {
                return Err("native playback is already attached".into());
            }
            let connector = self
                .0
                .as_mut()
                .ok_or_else(|| ValueConsumedError::for_item("connector"))?;
            super::ensure_not_started(connector, "RDPSND must be attached before connecting")?;
            if self.2.compatibility_rdpsnd {
                self.2.compatibility_rdpsnd = false;
                return Ok(());
            }
            if connector
                .static_channels
                .get_by_channel_name_key(&Rdpsnd::NAME)
                .is_some()
            {
                return Err("RDPSND channel name is already registered".into());
            }
            if !super::has_static_channel_space(&connector.static_channels, 1) {
                return Err("no space for RDPSND channel".into());
            }
            connector.attach_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend {})));

            Ok(())
        }

        /// Attaches native audio to this connector.
        ///
        /// Use a fresh `NativeAudio` for each connection.
        /// Playback attaches RDPDR without redirected devices when the channel is absent.
        /// Existing RDPDR configuration is preserved.
        /// An existing RDPSND channel prevents native playback from being attached,
        /// except for the silent compatibility channel installed for RDPDR.
        pub fn with_native_audio(&mut self, audio: &NativeAudio) -> Result<(), Box<IronRdpError>> {
            let connector = self
                .0
                .as_mut()
                .ok_or_else(|| ValueConsumedError::for_item("connector"))?;
            if self.1.is_some() {
                return Err("native audio is already attached to this connector".into());
            }
            super::ensure_not_started(connector, "native audio must be attached before connecting")?;
            audio.0.attach(connector, self.2.compatibility_rdpsnd)?;
            if audio.0.has_playback() {
                self.2.compatibility_rdpsnd = false;
            }
            self.1 = Some(std::sync::Arc::clone(&audio.0));
            Ok(())
        }

        // FIXME: We need to create opaque for ironrdp::rdpdr::Rdpdr
        /// Must use
        ///
        /// Announces a smartcard device. On Windows, calls are passed through to the local
        /// WinSCard service; elsewhere every call fails with `SCARD_E_NO_SERVICE`.
        ///
        /// Preserves the drives selected in `ConfigBuilder`.
        /// On Linux and macOS, fails when a drive is selected.
        /// Drive IDs start at one, so the smartcard device ID must not match a selected drive.
        /// Call before connecting.
        /// When RDPSND is absent, a silent channel is installed because Windows servers do not communicate on RDPDR
        /// without it ([MS-RDPEFS] 2.1, "Transport", Appendix A, note 1).
        ///
        /// Some WinSCard calls complete asynchronously: call `ActiveStage::poll_rdpdr_deferred`
        /// periodically to send their results to the server.
        ///
        /// [MS-RDPEFS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/fd28bfd9-dae2-4a78-abe1-b4efa208b7aa#Appendix_A_1
        pub fn with_static_channel_rdpdr(
            &mut self,
            computer_name: &str,
            smart_card_device_id: u32,
        ) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            super::ensure_not_started(connector, "RDPDR must be attached before connecting")?;
            if self.2.smartcard {
                return Err("smartcard RDPDR is already configured".into());
            }
            let existing_rdpdr = connector
                .static_channels
                .get_by_channel_name_key(&ironrdp::rdpdr::Rdpdr::NAME)
                .is_some();
            if existing_rdpdr
                && connector
                    .static_channels
                    .get_by_type::<ironrdp::rdpdr::Rdpdr>()
                    .is_none()
            {
                return Err("RDPDR channel name is already registered".into());
            }
            let existing_rdpsnd = connector
                .static_channels
                .get_by_channel_name_key(&ironrdp::rdpsnd::client::Rdpsnd::NAME)
                .is_some();
            let needed = usize::from(!existing_rdpdr) + usize::from(!existing_rdpsnd);
            if !super::has_static_channel_space(&connector.static_channels, needed) {
                return Err("no space for RDPDR and RDPSND channels".into());
            }

            let rdpdr = self.2.create_rdpdr(computer_name, Some(smart_card_device_id))?;
            let connector = self
                .0
                .as_mut()
                .ok_or_else(|| ValueConsumedError::for_item("connector"))?;
            connector.attach_static_channel(rdpdr);
            if !existing_rdpsnd {
                super::attach_rdpdr_compatibility_rdpsnd(connector);
                self.2.compatibility_rdpsnd = true;
            }

            self.2.smartcard = true;

            Ok(())
        }

        fn with_dvc<T>(&mut self, processor: T) -> Result<(), Box<IronRdpError>>
        where
            T: DvcClientProcessor + 'static,
        {
            if self
                .1
                .as_ref()
                .is_some_and(|audio| audio.reserves_dynamic_channel(processor.channel_name()))
            {
                return Err("native audio dynamic channel is reserved".into());
            }
            let Some(connector) = &mut self.0 else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            super::ensure_not_started(connector, "dynamic channels must be attached before connecting")?;

            let capture = audio_channel_kind(processor.channel_name()) == Some(AudioChannelKind::Capture);
            let drdynvc = match connector.get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>() {
                Some(processor) => processor,
                None => {
                    connector.attach_static_channel(ironrdp::dvc::DrdynvcClient::new());
                    connector
                        .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                        .expect("DrdynvcClient should be initialized above")
                }
            };

            if Self::has_direct_dvc_listener(drdynvc, processor.channel_name()) {
                return Err("dynamic channel name is already registered as a direct DVC".into());
            }

            drdynvc.attach_dynamic_channel(processor);
            connector.config.enable_audio_capture |= capture;

            Ok(())
        }

        /// Call before connecting.
        pub fn with_dynamic_channel_display_control(&mut self) -> Result<(), Box<IronRdpError>> {
            self.with_dvc(DisplayControlClient::new(|c| {
                info!(display_control_capabilities = ?c, "DisplayControl capabilities received");
                Ok(Vec::new())
            }))
        }

        /// Attaches the MS-RDPEGFX dynamic graphics pipeline channel and advertises EGFX capability.
        /// Call before connecting.
        pub fn with_dynamic_channel_egfx(&mut self) -> Result<(), Box<IronRdpError>> {
            self.with_dvc(GraphicsPipelineClient::new(Box::new(FfiEgfxHandler), None))?;
            if let Some(connector) = self.0.as_mut() {
                connector.config.support_dyn_vc_gfx_protocol = true;
            }
            Ok(())
        }

        /// Attaches the MS-RDPEECO dynamic echo channel.
        /// Call before connecting.
        pub fn with_dynamic_channel_echo(&mut self) -> Result<(), Box<IronRdpError>> {
            self.with_dvc(EchoClient::new())
        }

        /// Attaches the MS-RDPEI dynamic channel so the client can send touch frames.
        ///
        /// `max_touch_contacts` is the `maxTouchContacts` advertised in `RDPINPUT_CS_READY_PDU`
        /// ([MS-RDPEI] 2.2.3.2 "Client Ready PDU") and is the limit to give `TouchFrameBuilder`.
        /// `show_touch_visuals` asks the server to draw its touch visuals.
        /// Protocol version 2 is advertised, which covers touch and pen frames; multipen injection is
        /// not requested, so pen frames use `deviceId` 0.
        /// Call before connecting.
        ///
        /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
        pub fn with_dynamic_channel_rdpei(
            &mut self,
            max_touch_contacts: u16,
            show_touch_visuals: bool,
        ) -> Result<(), Box<IronRdpError>> {
            let flags = if show_touch_visuals {
                CsReadyFlags::SHOW_TOUCH_VISUALS
            } else {
                CsReadyFlags::empty()
            };
            self.with_dvc(RdpeiClient::new(
                max_touch_contacts,
                flags,
                RdpInputProtocolVersion::V200,
            ))
        }

        /// Call before connecting.
        pub fn with_dynamic_channel_pipe_proxy(
            &mut self,
            config: &DvcPipeProxyConfig,
        ) -> Result<(), Box<IronRdpError>> {
            if self.1.as_ref().is_some_and(|audio| {
                config
                    .descriptors
                    .iter()
                    .any(|descriptor| audio.reserves_dynamic_channel(&descriptor.channel_name))
            }) {
                return Err("native audio dynamic channel is reserved".into());
            }

            let has_direct_collision = self.0.as_mut().is_some_and(|connector| {
                connector
                    .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                    .is_some_and(|drdynvc| {
                        config
                            .descriptors
                            .iter()
                            .any(|descriptor| Self::has_direct_dvc_listener(drdynvc, &descriptor.channel_name))
                    })
            });
            if has_direct_collision {
                return Err("dynamic channel name is already registered as a direct DVC".into());
            }

            for descriptor in &config.descriptors {
                let sink = config.message_sink.0.clone();
                let proxy = DvcNamedPipeProxy::new(
                    &descriptor.channel_name,
                    &descriptor.pipe_name,
                    move |channel_id, svc_message| {
                        let _ = sink.send(DvcPipeProxyMessageInner(channel_id, svc_message));
                        Ok(())
                    },
                );
                self.with_dvc(proxy)?;
            }
            Ok(())
        }

        /// Registers event-driven listeners for dynamic virtual channels ([MS-RDPEDYC]).
        ///
        /// Rejects duplicate names and names already registered by another listener.
        /// This includes built-in channels and pipe proxies.
        /// Call before connecting.
        ///
        /// [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
        pub fn with_dynamic_channel_direct(&mut self, config: &DirectDvcConfig) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            super::ensure_not_started(connector, "dynamic channels must be attached before connecting")?;

            let mut channel_names = std::collections::BTreeSet::new();
            for channel_name in &config.channel_names {
                if !channel_names.insert(channel_name) {
                    return Err("direct DVC channel name is registered more than once".into());
                }
            }

            if connector
                .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                .is_some_and(|drdynvc| {
                    config
                        .channel_names
                        .iter()
                        .any(|channel_name| drdynvc.has_channel_name(channel_name))
                })
            {
                return Err("dynamic channel name is already registered".into());
            }

            if config.channel_names.is_empty() {
                return Ok(());
            }

            if connector
                .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                .is_none()
            {
                connector.attach_static_channel(ironrdp::dvc::DrdynvcClient::new());
            }
            let drdynvc = connector
                .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
                .ok_or("failed to attach DRDYNVC static channel")?;
            for channel_name in &config.channel_names {
                let name = channel_name.clone();
                let sink = config.event_sink.clone();
                drdynvc.attach_dynamic_channel_factory(channel_name.clone(), move || {
                    DirectDvcChannelProcessor::new(&sink, &name)
                });
            }
            if config
                .channel_names
                .iter()
                .any(|channel_name| audio_channel_kind(channel_name) == Some(AudioChannelKind::Capture))
            {
                connector.config.enable_audio_capture = true;
            }
            Ok(())
        }

        pub fn should_perform_security_upgrade(&self) -> Result<bool, Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            Ok(connector.should_perform_security_upgrade())
        }

        pub fn mark_security_upgrade_as_done(&mut self) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            connector.mark_security_upgrade_as_done();
            Ok(())
        }

        pub fn should_perform_credssp(&self) -> Result<bool, Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };

            Ok(connector.should_perform_credssp())
        }

        pub fn mark_credssp_as_done(&mut self) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            connector.mark_credssp_as_done();
            Ok(())
        }

        pub fn mark_credssp_as_done_with_kerberos(
            &mut self,
            kerberos_authenticated: bool,
        ) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            connector.mark_credssp_as_done_with_kerberos(kerberos_authenticated);
            Ok(())
        }

        /// Send X.224 with an explicit protocol set (VMConnect uses HYBRID only).
        pub fn initiate_with_security_protocol(
            &mut self,
            security_protocol: u32,
            write_buf: &mut WriteBuf,
        ) -> Result<Box<Written>, Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            let security_protocol = ironrdp::pdu::nego::SecurityProtocol::from_bits(security_protocol)
                .ok_or_else(|| ironrdp::connector::general_err!("invalid security protocol"))?;
            super::decide_audio_playback(connector, &self.2);
            let written = connector.initiate_with_security_protocol(security_protocol, &mut write_buf.0)?;
            Ok(Box::new(Written(written)))
        }

        /// Drop host identity after pre-X.224 CredSSP so it is not forwarded into guest RDP.
        pub fn clear_credentials_after_host_auth(&mut self) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            connector.config.credentials = ironrdp::connector::Credentials::UsernamePassword {
                username: String::new(),
                password: String::new(),
            };
            connector.config.domain = None;
            connector.config.autologon = false;
            Ok(())
        }

        /// Require EnhancedSecurityUpgrade with HYBRID, matching ironrdp-vmconnect::connect_front.
        pub fn ensure_selected_hybrid(&self) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            ironrdp_vmconnect::ensure_selected_credssp(&connector.state).map_err(Into::into)
        }

        pub fn step(&mut self, input: &[u8], write_buf: &mut WriteBuf) -> Result<Box<Written>, Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            // The FFI surface has no parameter through which the .NET caller could pass
            // when it read `input`, so this stamps on entry to the call instead. That is
            // at least as accurate as the other drivers' `last_read_at`, which is also a
            // post-read stamp taken right after the read completes rather than exactly
            // when the first byte arrived.
            super::decide_audio_playback(connector, &self.2);
            let written = connector.step(input, Some(monotonic_now()), &mut write_buf.0)?;
            Ok(Box::new(Written(written)))
        }

        pub fn step_no_input(&mut self, write_buf: &mut WriteBuf) -> Result<Box<Written>, Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            super::decide_audio_playback(connector, &self.2);
            let written = connector.step_no_input(&mut write_buf.0)?;
            Ok(Box::new(Written(written)))
        }

        pub fn attach_static_cliprdr(&mut self, cliprdr: &mut Cliprdr) -> Result<(), Box<IronRdpError>> {
            let Some(connector) = self.0.as_mut() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };

            let Some(cliprdr) = cliprdr.0.take() else {
                return Err(ValueConsumedError::for_item("cliprdr").into());
            };

            connector.attach_static_channel(cliprdr);
            Ok(())
        }

        pub fn next_pdu_hint<'a>(&'a self) -> Result<Option<Box<PduHint<'a>>>, Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            tracing::trace!(pdu_hint=?connector.next_pdu_hint(), "Reading next PDU hint");
            Ok(connector.next_pdu_hint().map(PduHint).map(Box::new))
        }

        #[diplomat::attr(auto, getter = "dyn_state")]
        pub fn get_dyn_state<'a>(&'a self) -> Result<Box<DynState<'a>>, Box<IronRdpError>> {
            let Some(connector) = self.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            Ok(Box::new(DynState(connector.state())))
        }

        pub fn consume_and_cast_to_client_connector_state(
            &mut self,
        ) -> Result<Box<ClientConnectorState>, Box<IronRdpError>> {
            let Some(connector) = self.0.take() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            Ok(Box::new(ClientConnectorState(Some(connector.state), self.1.take())))
        }
    }

    #[diplomat::opaque]
    pub struct PduHint<'a>(pub &'a dyn ironrdp::pdu::PduHint);

    impl<'a> PduHint<'a> {
        pub fn find_size(&'a self, bytes: &[u8]) -> Result<Box<crate::utils::ffi::OptionalUsize>, Box<IronRdpError>> {
            let pdu_hint = self.0;
            // TODO C# NuGet is only used on client-side so we probably don’t need to break the ABI for that just now.
            let size = pdu_hint.find_size(bytes)?.map(|(_match, size)| size);
            Ok(Box::new(crate::utils::ffi::OptionalUsize(size)))
        }
    }

    #[diplomat::opaque]
    pub struct DynState<'a>(pub &'a dyn ironrdp::connector::State);

    impl<'a> DynState<'a> {
        #[diplomat::attr(auto, getter = "name")]
        pub fn get_name(&'a self, writeable: &'a mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            let name = self.0.name();
            write!(writeable, "{name}")?;
            Ok(())
        }

        pub fn is_terminal(&'a self) -> bool {
            self.0.is_terminal()
        }
    }

    #[diplomat::opaque]
    pub struct ChannelConnectionSequence(pub ironrdp::connector::ChannelConnectionSequence);

    #[diplomat::opaque]
    pub struct LicenseExchangeSequence(pub ironrdp::connector::LicenseExchangeSequence);
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use ironrdp::connector::AudioPlaybackMode as PlaybackRequest;

    use super::ffi::ClientConnector;
    use crate::audio::ffi::NativeAudio;
    use crate::connector::config::ffi::{AudioPlaybackMode, ConfigBuilder, PerformanceFlags};
    use crate::dvc::direct_channel::ffi::{DirectDvcConfig, DirectDvcEventQueue};
    use crate::dvc::dvc_pipe_proxy_message_queue::ffi::DvcPipeProxyMessageQueue;
    use crate::dvc::ffi::{DvcPipeProxyConfig, DvcPipeProxyDescriptor};
    use crate::pdu::ffi::WriteBuf;

    fn capture_audio() -> Result<Box<NativeAudio>, &'static str> {
        NativeAudio::new(false, true, "", "", 0).map_err(|_| "audio settings")
    }

    fn default_builder() -> Box<ConfigBuilder> {
        let mut builder = ConfigBuilder::new();
        builder.with_username_and_password("user", "password");
        builder.set_desktop_size(768, 1024);
        builder.set_client_name("client");
        builder.set_client_dir("C:\\");
        builder.set_performance_flags(&PerformanceFlags::new_default());
        builder
    }

    fn default_connector() -> Result<Box<ClientConnector>, &'static str> {
        let builder = default_builder();
        let config = builder.build().map_err(|_| "config")?;
        ClientConnector::new(&config, "127.0.0.1:0").map_err(|_| "connector")
    }

    fn decided_playback(connector: &ClientConnector) -> Result<Option<PlaybackRequest>, &'static str> {
        Ok(connector.0.as_ref().ok_or("connector")?.config.audio_playback_mode)
    }

    /// Runs the first connection step, where the connector decides its playback request, and returns that request.
    fn requested_playback(connector: &mut ClientConnector) -> Result<PlaybackRequest, &'static str> {
        connector
            .step_no_input(&mut WriteBuf::new())
            .map_err(|_| "first connection step")?;
        decided_playback(connector)?.ok_or("playback request")
    }

    fn connector_with_playback_setting(
        setting: Option<AudioPlaybackMode>,
    ) -> Result<Box<ClientConnector>, &'static str> {
        let mut builder = default_builder();
        builder.audio_playback_mode = setting;
        let config = builder.build().map_err(|_| "config")?;
        ClientConnector::new(&config, "127.0.0.1:0").map_err(|_| "connector")
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn smartcard_compatibility_channel_keeps_default_playback_disabled() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(None)?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn smartcard_compatibility_channel_alone_requests_no_playback_over_client_choice() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Client))?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn server_playback_choice_is_followed_with_a_playback_channel() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Server))?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Server);
        Ok(())
    }

    // oracle: mutant accept a playback DVC after the playback request was decided
    #[test]
    fn playback_dvc_after_first_step_is_rejected() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_dynamic_channel_display_control()
            .map_err(|_| "display control")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);

        assert!(!attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        assert!(!attach_direct(
            &mut connector,
            ironrdp::rdpsnd::client::LOSSY_DVC_CHANNEL_NAME
        )?);
        let drdynvc = connector
            .0
            .as_mut()
            .ok_or("connector")?
            .get_static_channel_processor::<ironrdp::dvc::DrdynvcClient>()
            .ok_or("dynamic channels")?;
        assert!(!crate::audio::has_audio_channel(
            drdynvc,
            crate::audio::AudioChannelKind::Playback
        ));
        Ok(())
    }

    fn connector_with_static_playback() -> Result<Box<ClientConnector>, &'static str> {
        let mut connector = default_connector()?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        Ok(connector)
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn first_step_with_input_decides_playback() -> Result<(), &'static str> {
        let mut connector = connector_with_static_playback()?;
        connector
            .step(&[], &mut WriteBuf::new())
            .map_err(|_| "first connection step")?;
        assert_eq!(decided_playback(&connector)?, Some(PlaybackRequest::Client));
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn explicit_security_protocol_initiation_decides_playback() -> Result<(), &'static str> {
        let mut connector = connector_with_static_playback()?;
        connector
            .initiate_with_security_protocol(
                ironrdp::pdu::nego::SecurityProtocol::HYBRID.bits(),
                &mut WriteBuf::new(),
            )
            .map_err(|_| "connection request")?;
        assert_eq!(decided_playback(&connector)?, Some(PlaybackRequest::Client));
        Ok(())
    }

    // oracle: mutant decide a retried first step from the earlier decision instead of the application's choice
    #[test]
    fn retried_first_step_decides_from_the_application_choice() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Client))?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        // Stands in for a first step that decided the request and then failed before sending.
        let ClientConnector(Some(inner), _, rdpdr, _) = &mut *connector else {
            return Err("connector");
        };
        super::decide_audio_playback(inner, rdpdr);
        assert_eq!(decided_playback(&connector)?, Some(PlaybackRequest::Disabled));

        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4602602557
    #[test]
    fn capture_only_native_audio_requests_no_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector.with_native_audio(&*capture_audio()?).map_err(|_| "capture")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn explicit_playback_disablement_is_followed_with_a_playback_channel() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Disabled))?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn capture_before_smartcard_requests_no_playback_over_client_choice() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Client))?;
        connector.with_native_audio(&*capture_audio()?).map_err(|_| "capture")?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn capture_after_smartcard_requests_no_playback_over_client_choice() -> Result<(), &'static str> {
        let mut connector = connector_with_playback_setting(Some(AudioPlaybackMode::Client))?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        connector.with_native_audio(&*capture_audio()?).map_err(|_| "capture")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    fn rdpsnd_channel_ptr(connector: &ClientConnector) -> Result<*const ironrdp::rdpsnd::client::Rdpsnd, &'static str> {
        connector
            .0
            .as_ref()
            .and_then(|connector| {
                connector
                    .static_channels
                    .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
            })
            .and_then(|channel| channel.channel_processor_downcast_ref::<ironrdp::rdpsnd::client::Rdpsnd>())
            .map(core::ptr::from_ref)
            .ok_or("RDPSND channel")
    }

    /// Checks that playback is advertised through an RDPSND channel other than the silent compatibility one.
    fn assert_rdpsnd_playback(connector: &mut ClientConnector) -> Result<(), &'static str> {
        rdpsnd_channel_ptr(connector)?;
        assert!(!connector.2.compatibility_rdpsnd);
        assert_eq!(requested_playback(connector)?, PlaybackRequest::Client);
        Ok(())
    }

    fn assert_native_playback(connector: &mut ClientConnector) -> Result<(), &'static str> {
        assert!(connector.1.as_ref().is_some_and(|audio| audio.has_playback()));
        assert_rdpsnd_playback(connector)
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn static_playback_before_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        let rdpsnd = rdpsnd_channel_ptr(&connector)?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(rdpsnd, rdpsnd_channel_ptr(&connector)?);
        assert_rdpsnd_playback(&mut connector)
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn static_playback_after_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        assert_rdpsnd_playback(&mut connector)
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn dynamic_playback_before_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_direct(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        )?);
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn dynamic_playback_after_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert!(attach_direct(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        )?);
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn playback_proxy_before_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn playback_proxy_after_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn native_playback_before_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let audio = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio")?;
        connector.with_native_audio(&audio).map_err(|_| "native audio")?;
        let rdpsnd = rdpsnd_channel_ptr(&connector)?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        assert_eq!(rdpsnd, rdpsnd_channel_ptr(&connector)?);
        assert_native_playback(&mut connector)
    }

    // oracle: intent ffi/src/connector/INTENT.md §attachment-order
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn native_playback_after_smartcard_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let audio = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio")?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "smartcard")?;
        connector.with_native_audio(&audio).map_err(|_| "native audio")?;
        assert_native_playback(&mut connector)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn connector_with_drive(setting: Option<AudioPlaybackMode>) -> Result<Box<ClientConnector>, &'static str> {
        let root = std::env::current_dir().map_err(|_| "current directory")?;
        let root = root.to_string_lossy();
        let mut builder = default_builder();
        builder.audio_playback_mode = setting;
        // Only Windows drives can be read-only.
        builder
            .add_redirected_drive("Shared", &root, cfg!(windows))
            .map_err(|_| "drive")?;
        let config = builder.build().map_err(|_| "config")?;
        ClientConnector::new(&config, "127.0.0.1:0").map_err(|_| "connector")
    }

    #[cfg(windows)]
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn drive_compatibility_channel_keeps_playback_disabled_by_default() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(None)?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    #[cfg(windows)]
    // oracle: mutant drop drive compatibility when static playback is added later
    #[test]
    fn static_playback_can_follow_drive_compatibility() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(None)?;
        connector.with_static_channel_rdp_snd().map_err(|_| "static playback")?;
        assert_rdpsnd_playback(&mut connector)
    }

    #[cfg(windows)]
    // oracle: mutant drop drive compatibility when dynamic playback is added later
    #[test]
    fn dynamic_playback_can_follow_drive_compatibility() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(None)?;
        assert!(attach_direct(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        )?);
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    #[cfg(windows)]
    // oracle: mutant drop drive compatibility when native playback is added later
    #[test]
    fn native_playback_can_follow_drive_compatibility() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(None)?;
        let audio = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio")?;
        connector.with_native_audio(&audio).map_err(|_| "native audio")?;
        assert_native_playback(&mut connector)
    }

    #[cfg(windows)]
    // oracle: intent ffi/src/connector/INTENT.md §playback-request
    #[test]
    fn drive_compatibility_channel_alone_requests_no_playback_over_client_choice() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(Some(AudioPlaybackMode::Client))?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    fn rdpdr_channel_ptr(connector: &ClientConnector) -> Result<*const ironrdp::rdpdr::Rdpdr, &'static str> {
        connector
            .0
            .as_ref()
            .and_then(|connector| connector.static_channels.get_by_type::<ironrdp::rdpdr::Rdpdr>())
            .and_then(|channel| channel.channel_processor_downcast_ref::<ironrdp::rdpdr::Rdpdr>())
            .map(core::ptr::from_ref)
            .ok_or("RDPDR channel")
    }

    #[derive(Debug)]
    struct TestStaticChannel(ironrdp::pdu::gcc::ChannelName);

    ironrdp_core::impl_as_any!(TestStaticChannel);

    impl ironrdp::svc::SvcProcessor for TestStaticChannel {
        fn channel_name(&self) -> ironrdp::pdu::gcc::ChannelName {
            self.0.clone()
        }

        fn process(&mut self, _payload: &[u8]) -> ironrdp::pdu::PduResult<Vec<ironrdp::svc::SvcMessage>> {
            Ok(Vec::new())
        }
    }

    impl ironrdp::svc::SvcClientProcessor for TestStaticChannel {}

    fn add_test_static_channel(connector: &mut ClientConnector, name: &str) -> Result<(), &'static str> {
        let name = ironrdp::pdu::gcc::ChannelName::from_utf8(name).ok_or("test channel name")?;
        connector
            .0
            .as_mut()
            .ok_or("connector")?
            .static_channels
            .insert_dynamic(TestStaticChannel(name))
            .ok_or("static channel capacity")?;
        Ok(())
    }

    fn add_test_static_channels(connector: &mut ClientConnector, count: usize) -> Result<(), &'static str> {
        for index in 0..count {
            add_test_static_channel(connector, &format!("C{index:06}"))?;
        }
        Ok(())
    }

    // oracle: mutant replace a foreign RDPDR channel after a rejected smartcard attachment
    #[test]
    fn foreign_rdpdr_name_collision_preserves_channels_and_connector() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        add_test_static_channel(&mut connector, "rdpdr")?;
        let channels = connector.0.as_ref().ok_or("connector")?.static_channels.len();
        let name = ironrdp::rdpdr::Rdpdr::NAME;
        let key_before = connector
            .0
            .as_ref()
            .and_then(|inner| inner.static_channels.get_by_channel_name_key(&name))
            .map(|(key, _)| key)
            .ok_or("foreign RDPDR channel")?;

        assert!(connector.with_static_channel_rdpdr("client", 42).is_err());

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(inner.static_channels.len(), channels);
        assert_eq!(
            inner.static_channels.get_by_channel_name_key(&name).map(|(key, _)| key),
            Some(key_before)
        );
        connector
            .with_static_channel_rdp_snd()
            .map_err(|_| "connector remained usable")?;
        Ok(())
    }

    // oracle: mutant mutate connector channels when RDPDR attachment lacks capacity
    #[test]
    fn insufficient_rdpdr_capacity_preserves_channels_and_connector() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        add_test_static_channels(&mut connector, ironrdp::svc::MAX_STATIC_CHANNELS - 1)?;
        let channels = connector.0.as_ref().ok_or("connector")?.static_channels.len();

        assert!(connector.with_static_channel_rdpdr("client", 42).is_err());

        assert_eq!(connector.0.as_ref().ok_or("connector")?.static_channels.len(), channels);
        connector
            .with_static_channel_rdp_snd()
            .map_err(|_| "connector remained usable")?;
        assert_eq!(
            connector.0.as_ref().ok_or("connector")?.static_channels.len(),
            ironrdp::svc::MAX_STATIC_CHANNELS
        );
        Ok(())
    }

    // oracle: mutant report success when a foreign RDPSND channel blocks the attachment
    #[test]
    fn foreign_rdpsnd_name_collision_preserves_channels_and_requests_no_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        add_test_static_channel(&mut connector, "rdpsnd")?;
        let channels = connector.0.as_ref().ok_or("connector")?.static_channels.len();

        assert!(connector.with_static_channel_rdp_snd().is_err());

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(inner.static_channels.len(), channels);
        assert!(rdpsnd_channel_ptr(&connector).is_err());
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: mutant report success when RDPSND attachment lacks capacity
    #[test]
    fn insufficient_rdpsnd_capacity_preserves_channels_and_requests_no_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        add_test_static_channels(&mut connector, ironrdp::svc::MAX_STATIC_CHANNELS)?;

        assert!(connector.with_static_channel_rdp_snd().is_err());

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(inner.static_channels.len(), ironrdp::svc::MAX_STATIC_CHANNELS);
        assert!(rdpsnd_channel_ptr(&connector).is_err());
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: mutant reject RDPDR attachment when it exactly fills static channel capacity
    #[test]
    fn rdpdr_attachment_succeeds_at_exact_static_channel_capacity() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        add_test_static_channels(&mut connector, ironrdp::svc::MAX_STATIC_CHANNELS - 2)?;

        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "RDPDR fits in the remaining capacity")?;

        assert_eq!(
            connector.0.as_ref().ok_or("connector")?.static_channels.len(),
            ironrdp::svc::MAX_STATIC_CHANNELS
        );
        Ok(())
    }

    // oracle: mutant attach RDPDR after connection negotiation has started
    #[test]
    fn late_rdpdr_attachment_preserves_connector_state() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let mut output = WriteBuf::new();
        connector.step_no_input(&mut output).map_err(|_| "start connection")?;
        let channels = connector.0.as_ref().ok_or("connector")?.static_channels.len();

        assert!(connector.with_static_channel_rdpdr("client", 42).is_err());

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(inner.static_channels.len(), channels);
        assert!(matches!(
            inner.state,
            ironrdp::connector::ClientConnectorState::ConnectionInitiationWaitConfirm { .. }
        ));
        Ok(())
    }

    #[cfg(windows)]
    fn negotiate_drive_and_smartcard_capabilities(
        rdpdr: &mut ironrdp::rdpdr::Rdpdr,
    ) -> Result<(), Box<dyn core::error::Error>> {
        use ironrdp::rdpdr::pdu::RdpdrPdu;
        use ironrdp::rdpdr::pdu::efs::{CapabilityMessage, CoreCapability, CoreCapabilityKind};
        use ironrdp::svc::SvcProcessor as _;
        use ironrdp_core::{decode, encode_vec};

        // oracle: spec MS-RDPEFS §3.2.5.1.7, §3.2.5.1.8
        let server_capabilities = RdpdrPdu::CoreCapability(CoreCapability {
            capabilities: vec![
                CapabilityMessage::new_general(1),
                CapabilityMessage::new_drive(),
                CapabilityMessage::new_smartcard(),
            ],
            kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
        });
        let responses = rdpdr.process(&encode_vec(&server_capabilities)?)?;
        assert_eq!(responses.len(), 1);
        let response = responses[0].encode_unframed_pdu()?;
        let RdpdrPdu::CoreCapability(response) = decode::<RdpdrPdu>(&response)? else {
            return Err("expected client core capability response".into());
        };
        assert_eq!(response.kind, CoreCapabilityKind::ClientCoreCapabilityResponse);
        assert!(response.capabilities.contains(&CapabilityMessage::new_drive()));
        assert!(response.capabilities.contains(&CapabilityMessage::new_smartcard()));
        Ok(())
    }

    #[cfg(windows)]
    // oracle: mutant lose configured drives when smartcard RDPDR precedes native audio
    #[test]
    fn configured_drives_survive_smartcard_then_audio() -> Result<(), Box<dyn core::error::Error>> {
        assert_drives_survive_attachments("smartcard-then-audio", |connector, audio| {
            connector
                .with_static_channel_rdpdr("client", 42)
                .map_err(|_| "smartcard")?;
            connector.with_native_audio(audio).map_err(|_| "attach audio")
        })
    }

    #[cfg(windows)]
    // oracle: mutant lose configured drives when native audio precedes smartcard RDPDR
    #[test]
    fn configured_drives_survive_audio_then_smartcard() -> Result<(), Box<dyn core::error::Error>> {
        assert_drives_survive_attachments("audio-then-smartcard", |connector, audio| {
            connector.with_native_audio(audio).map_err(|_| "attach audio")?;
            connector
                .with_static_channel_rdpdr("client", 42)
                .map_err(|_| "smartcard")
        })
    }

    #[cfg(windows)]
    fn assert_drives_survive_attachments(
        test_name: &str,
        attach: impl FnOnce(&mut ClientConnector, &NativeAudio) -> Result<(), &'static str>,
    ) -> Result<(), Box<dyn core::error::Error>> {
        use ironrdp::rdpdr::pdu::RdpdrPdu;
        use ironrdp::rdpdr::pdu::efs::{
            CreateDisposition, CreateOptions, DesiredAccess, DeviceCreateRequest, DeviceIoRequest, DeviceIoResponse,
            DeviceWriteRequest, FileAttributes, MajorFunction, MinorFunction, NtStatus, ServerDeviceAnnounceResponse,
            SharedAccess, VersionAndIdPdu, VersionAndIdPduKind,
        };
        use ironrdp::svc::SvcProcessor as _;
        use ironrdp_core::{ReadCursor, WriteCursor, decode, encode_vec};

        struct TestFile(std::path::PathBuf);
        impl Drop for TestFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let root = std::env::current_dir()?;
        let file_name = format!("ffi-drive-test-{}-{test_name}", std::process::id());
        let path = root.join(&file_name);
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let _file = TestFile(path.clone());
        drop(file);
        let root = root.to_string_lossy();
        let mut builder = default_builder();
        builder
            .add_redirected_drive("ReadOnly", &root, true)
            .map_err(|_| "read-only drive")?;
        builder
            .add_redirected_drive("Writable", &root, false)
            .map_err(|_| "writable drive")?;
        let config = builder.build().map_err(|_| "configuration")?;
        let mut connector = ClientConnector::new(&config, "127.0.0.1:0").map_err(|_| "connector")?;
        let audio = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio")?;
        attach(&mut connector, &audio)?;
        let rdpdr = connector
            .0
            .as_mut()
            .ok_or("connector")?
            .get_static_channel_processor_mut::<ironrdp::rdpdr::Rdpdr>()
            .ok_or("RDPDR")?;
        let version = |kind| {
            RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: 12,
                client_id: 0x1234,
                kind,
            })
        };
        rdpdr.process(&encode_vec(&version(VersionAndIdPduKind::ServerAnnounceRequest))?)?;
        negotiate_drive_and_smartcard_capabilities(rdpdr)?;
        rdpdr.process(&encode_vec(&version(VersionAndIdPduKind::ServerClientIdConfirm))?)?;
        let announcements = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon)?)?;
        let mut drives = Vec::new();
        for message in announcements {
            let bytes = message.encode_unframed_pdu()?;
            if let RdpdrPdu::ClientDeviceListAnnounce(list) = decode::<RdpdrPdu>(&bytes)? {
                for device in list.device_list {
                    drives.push((device.device_id(), device.device_data().to_vec()));
                }
            }
        }
        assert!(drives.contains(&(1, b"ReadOnly\0".to_vec())));
        assert!(drives.contains(&(2, b"Writable\0".to_vec())));
        for device_id in [1, 2] {
            let response = RdpdrPdu::ServerDeviceAnnounceResponse(ServerDeviceAnnounceResponse {
                device_id,
                result_code: NtStatus::SUCCESS,
            });
            rdpdr.process(&encode_vec(&response)?)?;
        }

        let request_header = |device_id, file_id, major_function| DeviceIoRequest {
            device_id,
            file_id,
            completion_id: 1,
            major_function,
            minor_function: MinorFunction::from(0),
        };
        for (name, device_id, access, expected_status) in [
            (
                "read-only drive rejects writes",
                1,
                DesiredAccess::GENERIC_READ,
                NtStatus::MEDIA_WRITE_PROTECTED,
            ),
            (
                "writable drive accepts writes",
                2,
                DesiredAccess::GENERIC_WRITE,
                NtStatus::SUCCESS,
            ),
        ] {
            let request = DeviceCreateRequest {
                device_io_request: request_header(device_id, 0, MajorFunction::Create),
                desired_access: access,
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::FILE_SHARE_READ | SharedAccess::FILE_SHARE_WRITE,
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::empty(),
                path: format!("\\{file_name}"),
            };
            let mut encoded = encode_vec(&RdpdrPdu::DeviceIoRequest(request.device_io_request.clone()))?;
            encoded.resize(4 + request.size(), 0);
            request.encode(&mut WriteCursor::new(&mut encoded[4..]))?;
            let messages = rdpdr.process(&encoded)?;
            let bytes = messages[0].encode_unframed_pdu()?;
            let mut cursor = ReadCursor::new(&bytes[4..]);
            let reply = DeviceIoResponse::decode(&mut cursor)?;
            assert_eq!(reply.io_status, NtStatus::SUCCESS);
            let opened = ironrdp::rdpdr::pdu::efs::DeviceCreateResponse::decode(reply, &mut cursor)?;
            let write = DeviceWriteRequest {
                device_io_request: request_header(device_id, opened.file_id, MajorFunction::Write),
                offset: 0,
                write_data: b"ok".to_vec(),
            };
            let mut encoded = encode_vec(&RdpdrPdu::DeviceIoRequest(write.device_io_request.clone()))?;
            encoded.resize(4 + write.size(), 0);
            write.encode(&mut WriteCursor::new(&mut encoded[4..]))?;
            let messages = rdpdr.process(&encoded)?;
            let bytes = messages[0].encode_unframed_pdu()?;
            let reply = DeviceIoResponse::decode(&mut ReadCursor::new(&bytes[4..]))?;
            assert_eq!(reply.io_status, expected_status, "{name}");
        }
        drop(connector);
        assert_eq!(std::fs::read(path)?, b"ok");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // oracle: mutant announce the Unix drive under another name or ID, or serve it from a directory other than its root
    #[test]
    fn unix_drive_is_announced_and_serves_its_root() -> Result<(), Box<dyn core::error::Error>> {
        use ironrdp::rdpdr::pdu::RdpdrPdu;
        use ironrdp::rdpdr::pdu::efs::{CreateDisposition, CreateOptions, DesiredAccess, DeviceIoResponse, NtStatus};
        use ironrdp::rdpdr::server::{NoopRdpdrServerBackend, RdpdrServer};
        use ironrdp::svc::SvcProcessor as _;
        use ironrdp_core::{ReadCursor, decode};

        // The working directory of the tests is the crate directory, so only this root holds `lib.rs`.
        let mut builder = default_builder();
        builder
            .add_redirected_drive("Shared", concat!(env!("CARGO_MANIFEST_DIR"), "/src"), false)
            .map_err(|_| "drive")?;
        let config = builder.build().map_err(|_| "configuration")?;
        let mut connector = ClientConnector::new(&config, "127.0.0.1:0").map_err(|_| "connector")?;
        let rdpdr = connector
            .0
            .as_mut()
            .ok_or("connector")?
            .get_static_channel_processor_mut::<ironrdp::rdpdr::Rdpdr>()
            .ok_or("RDPDR")?;

        let mut server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
        let mut to_client = std::collections::VecDeque::from(server.start()?);
        let mut drives = Vec::new();
        while let Some(message) = to_client.pop_front() {
            for reply in rdpdr.process(&message.encode_unframed_pdu()?)? {
                let reply = reply.encode_unframed_pdu()?;
                if let RdpdrPdu::ClientDeviceListAnnounce(list) = decode::<RdpdrPdu>(&reply)? {
                    for device in list.device_list {
                        drives.push((device.device_id(), device.device_data().to_vec()));
                    }
                }
                to_client.extend(server.process(&reply)?);
            }
        }
        assert_eq!(drives, [(1, b"Shared\0".to_vec())]);

        let request = server.drive_create(
            1,
            "\\lib.rs",
            DesiredAccess::GENERIC_READ,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )?;
        let replies = rdpdr.process(&request.first().ok_or("create request")?.encode_unframed_pdu()?)?;
        let reply = replies.first().ok_or("create response")?.encode_unframed_pdu()?;
        let reply = DeviceIoResponse::decode(&mut ReadCursor::new(&reply[4..]))?;
        assert_eq!(reply.io_status, NtStatus::SUCCESS);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // oracle: mutant attach a Unix drive backend that leaves smartcard calls unanswered,
    // or drop the drive when refusing
    #[test]
    fn unix_smartcard_with_a_drive_is_refused_without_replacing_the_channel() -> Result<(), &'static str> {
        let mut connector = connector_with_drive(None)?;
        let rdpdr = rdpdr_channel_ptr(&connector)?;

        assert!(connector.with_static_channel_rdpdr("client", 42).is_err());
        assert_eq!(rdpdr, rdpdr_channel_ptr(&connector)?);
        Ok(())
    }

    // oracle: mutant replace an existing RDPDR channel when attaching native playback
    #[test]
    fn smartcard_rdpdr_before_native_playback_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "attach RDPDR")?;
        let rdpdr = rdpdr_channel_ptr(&connector)?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;

        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach native playback")?;

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(rdpdr, rdpdr_channel_ptr(&connector)?);
        assert!(
            inner
                .static_channels
                .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                .is_some()
        );
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant discard native playback when attaching smartcard RDPDR
    #[test]
    fn smartcard_rdpdr_after_native_playback_preserves_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach native playback")?;
        let channel_count = connector.0.as_ref().ok_or("connector")?.static_channels.len();

        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "attach RDPDR")?;

        let inner = connector.0.as_ref().ok_or("connector")?;
        assert!(rdpdr_channel_ptr(&connector).is_ok());
        assert_eq!(channel_count, inner.static_channels.len());
        assert!(connector.1.is_some());
        assert!(
            inner
                .static_channels
                .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                .is_some()
        );
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant replace an existing smartcard RDPDR channel
    #[test]
    fn duplicate_smartcard_rdpdr_is_rejected_without_replacing_the_channel() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdpdr("client", 42)
            .map_err(|_| "attach RDPDR")?;
        let rdpdr = rdpdr_channel_ptr(&connector)?;

        assert!(connector.with_static_channel_rdpdr("client", 42).is_err());
        assert_eq!(rdpdr, rdpdr_channel_ptr(&connector)?);
        Ok(())
    }

    // oracle: mutant drop pre-existing playback state when attaching capture
    #[test]
    fn static_playback_before_capture_preserves_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector.with_static_channel_rdp_snd().map_err(|_| "attach playback")?;
        let playback = core::ptr::from_ref(
            connector
                .0
                .as_ref()
                .ok_or("connector")?
                .static_channels
                .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                .and_then(|channel| channel.channel_processor_downcast_ref::<ironrdp::rdpsnd::client::Rdpsnd>())
                .ok_or("playback")?,
        );
        connector
            .with_native_audio(&*capture_audio()?)
            .map_err(|_| "attach capture")?;
        let inner = connector.0.as_ref().ok_or("connector")?;
        assert!(inner.config.enable_audio_capture);
        assert_eq!(
            playback,
            core::ptr::from_ref(
                inner
                    .static_channels
                    .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                    .and_then(|channel| channel.channel_processor_downcast_ref::<ironrdp::rdpsnd::client::Rdpsnd>())
                    .ok_or("playback")?
            )
        );
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169797
    #[test]
    fn static_playback_after_capture_advertises_both() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_native_audio(&*capture_audio()?)
            .map_err(|_| "attach capture")?;
        connector.with_static_channel_rdp_snd().map_err(|_| "attach playback")?;
        let inner = connector.0.as_ref().ok_or("connector")?;
        assert!(inner.config.enable_audio_capture);
        assert!(
            inner
                .static_channels
                .get_by_type::<ironrdp::rdpsnd::client::Rdpsnd>()
                .is_some()
        );
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant allow native playback alongside static playback
    #[test]
    fn existing_static_playback_rejects_native_playback_without_consuming_audio() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector.with_static_channel_rdp_snd().map_err(|_| "attach playback")?;
        let audio = NativeAudio::new(true, true, "", "", 0).map_err(|_| "audio settings")?;
        let channel_count = connector.0.as_ref().ok_or("connector")?.static_channels.len();

        assert!(connector.with_native_audio(&audio).is_err());
        assert!(connector.1.is_none());
        let inner = connector.0.as_ref().ok_or("connector")?;
        assert_eq!(inner.static_channels.len(), channel_count);
        assert!(!inner.config.enable_audio_capture);

        let mut other = default_connector()?;
        other.with_native_audio(&audio).map_err(|_| "attach rejected audio")?;
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    fn attach_pipe_proxy(connector: &mut ClientConnector, channel_name: &str) -> bool {
        let queue = DvcPipeProxyMessageQueue::new(1);
        let sink = queue.get_sink();
        let descriptor = DvcPipeProxyDescriptor::new(channel_name, "test-pipe");
        let mut config = DvcPipeProxyConfig::new(&sink);
        config.add_pipe_proxy(&descriptor);

        connector.with_dynamic_channel_pipe_proxy(&config).is_ok()
    }

    fn attach_direct(connector: &mut ClientConnector, channel_name: &str) -> Result<bool, &'static str> {
        let queue = DirectDvcEventQueue::new(1).map_err(|_| "direct DVC queue")?;
        let mut config = DirectDvcConfig::new(&queue.get_sink());
        config.add_channel(channel_name);
        Ok(connector.with_dynamic_channel_direct(&config).is_ok())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604009562
    #[test]
    fn input_direct_attached_after_playback_advertises_capture() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector.with_native_audio(&playback).map_err(|_| "attach playback")?;
        assert!(attach_direct(&mut connector, ironrdp_rdpeai::CHANNEL_NAME)?);
        assert!(connector.0.as_ref().ok_or("connector")?.config.enable_audio_capture);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604009562
    #[test]
    fn playback_direct_attached_after_capture_advertises_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_native_audio(&*capture_audio()?)
            .map_err(|_| "attach capture")?;
        assert!(attach_direct(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        )?);
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant allow capture to reuse a direct AUDIO_INPUT channel
    #[test]
    fn capture_and_direct_input_reject_collisions_in_both_orders() -> Result<(), &'static str> {
        let mut first = default_connector()?;
        assert!(attach_direct(&mut first, ironrdp_rdpeai::CHANNEL_NAME)?);
        assert!(first.with_native_audio(&*capture_audio()?).is_err());
        let mut second = default_connector()?;
        second
            .with_native_audio(&*capture_audio()?)
            .map_err(|_| "attach capture")?;
        assert!(!attach_direct(&mut second, ironrdp_rdpeai::CHANNEL_NAME)?);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4602602700
    #[test]
    fn playback_proxy_attached_after_capture_advertises_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant drop pre-existing playback DVC state when attaching capture
    #[test]
    fn playback_proxy_attached_before_capture_advertises_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant drop pre-existing playback DVC state when attaching capture
    #[test]
    fn lossy_playback_proxy_before_capture_advertises_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::LOSSY_DVC_CHANNEL_NAME
        ));
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604009562
    #[test]
    fn lossy_playback_proxy_after_capture_advertises_playback() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::LOSSY_DVC_CHANNEL_NAME
        ));

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: mutant drop pre-existing capture DVC state when attaching playback
    #[test]
    fn input_proxy_attached_before_playback_advertises_capture() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(&mut connector, ironrdp_rdpeai::CHANNEL_NAME));
        assert!(connector.0.as_ref().ok_or("connector")?.config.enable_audio_capture);
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach playback-only audio")?;

        assert!(connector.0.as_ref().ok_or("connector")?.config.enable_audio_capture);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604009562
    #[test]
    fn input_proxy_attached_after_playback_advertises_capture() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach playback-only audio")?;
        assert!(attach_pipe_proxy(&mut connector, ironrdp_rdpeai::CHANNEL_NAME));

        assert!(connector.0.as_ref().ok_or("connector")?.config.enable_audio_capture);
        Ok(())
    }

    // oracle: mutant advertise audio for an unrelated dynamic channel
    #[test]
    fn unrelated_proxy_does_not_advertise_audio() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(&mut connector, "unrelated"));

        let config = &connector.0.as_ref().ok_or("connector")?.config;
        assert!(!config.enable_audio_capture);
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169797
    #[test]
    fn separately_attached_playback_survives_later_capture_configuration() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        connector
            .with_static_channel_rdp_snd()
            .map_err(|_| "attach playback channel")?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169797
    #[test]
    fn separately_attached_playback_after_capture_is_advertised() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        connector
            .with_static_channel_rdp_snd()
            .map_err(|_| "attach playback channel")?;

        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Client);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4602602700
    #[test]
    fn capture_only_audio_allows_playback_pipe_proxy() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::LOSSY_DVC_CHANNEL_NAME
        ));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169803
    #[test]
    fn capture_only_audio_reserves_input_pipe_proxy() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;

        assert!(!attach_pipe_proxy(&mut connector, ironrdp_rdpeai::CHANNEL_NAME));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604743100
    #[test]
    fn reserved_pipe_proxy_rejects_all_descriptors_without_mutation() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        let queue = DvcPipeProxyMessageQueue::new(1);
        let mut config = DvcPipeProxyConfig::new(&queue.get_sink());
        config.add_pipe_proxy(&DvcPipeProxyDescriptor::new(
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME,
            "playback-pipe",
        ));
        config.add_pipe_proxy(&DvcPipeProxyDescriptor::new(ironrdp_rdpeai::CHANNEL_NAME, "input-pipe"));

        assert!(connector.with_dynamic_channel_pipe_proxy(&config).is_err());
        let inner = connector.0.as_mut().ok_or("connector")?;
        let drdynvc = inner
            .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
            .ok_or("dynamic channels")?;
        assert!(!drdynvc.has_channel_name(ironrdp::rdpsnd::client::DVC_CHANNEL_NAME));
        assert!(drdynvc.has_channel_name(ironrdp_rdpeai::CHANNEL_NAME));
        assert_eq!(requested_playback(&mut connector)?, PlaybackRequest::Disabled);
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604743100
    #[test]
    fn rejected_proxy_batch_preserves_proxy_attached_before_audio() -> Result<(), &'static str> {
        use std::sync::mpsc::{self, TryRecvError};

        use crate::dvc::dvc_pipe_proxy_message_queue::ffi::DvcPipeProxyMessageSink;

        let mut connector = default_connector()?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let sink = DvcPipeProxyMessageSink(sender);
        let mut original = DvcPipeProxyConfig::new(&sink);
        original.add_pipe_proxy(&DvcPipeProxyDescriptor::new("other", "original-pipe"));
        connector
            .with_dynamic_channel_pipe_proxy(&original)
            .map_err(|_| "attach original proxy")?;
        drop(original);
        drop(sink);
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));

        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        let queue = DvcPipeProxyMessageQueue::new(1);
        let mut replacement = DvcPipeProxyConfig::new(&queue.get_sink());
        replacement.add_pipe_proxy(&DvcPipeProxyDescriptor::new("other", "replacement-pipe"));
        replacement.add_pipe_proxy(&DvcPipeProxyDescriptor::new(ironrdp_rdpeai::CHANNEL_NAME, "input-pipe"));

        assert!(connector.with_dynamic_channel_pipe_proxy(&replacement).is_err());
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604743100
    #[test]
    fn valid_proxy_batch_attaches_all_descriptors_after_audio() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        let queue = DvcPipeProxyMessageQueue::new(1);
        let mut config = DvcPipeProxyConfig::new(&queue.get_sink());
        config.add_pipe_proxy(&DvcPipeProxyDescriptor::new("first", "first-pipe"));
        config.add_pipe_proxy(&DvcPipeProxyDescriptor::new("second", "second-pipe"));

        connector
            .with_dynamic_channel_pipe_proxy(&config)
            .map_err(|_| "attach proxies")?;
        let drdynvc = connector
            .0
            .as_mut()
            .ok_or("connector")?
            .get_static_channel_processor_mut::<ironrdp::dvc::DrdynvcClient>()
            .ok_or("dynamic channels")?;
        assert!(drdynvc.has_channel_name("first"));
        assert!(drdynvc.has_channel_name("second"));
        assert!(drdynvc.has_channel_name(ironrdp_rdpeai::CHANNEL_NAME));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4604009562
    #[test]
    fn playback_proxy_attached_before_capture_only_audio_is_preserved() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));

        let capture = capture_audio()?;
        connector
            .with_native_audio(&capture)
            .map_err(|_| "attach capture-only audio")?;
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169803
    #[test]
    fn playback_only_audio_allows_input_pipe_proxy() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach playback-only audio")?;

        assert!(attach_pipe_proxy(&mut connector, ironrdp_rdpeai::CHANNEL_NAME));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169803
    #[test]
    fn playback_only_audio_reserves_playback_pipe_proxy() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;
        connector
            .with_native_audio(&playback)
            .map_err(|_| "attach playback-only audio")?;

        assert!(!attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        assert!(!attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::LOSSY_DVC_CHANNEL_NAME
        ));
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4603169803
    #[test]
    fn input_proxy_attached_before_capture_audio_is_rejected() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(&mut connector, ironrdp_rdpeai::CHANNEL_NAME));

        let capture = capture_audio()?;
        assert!(connector.with_native_audio(&capture).is_err());
        Ok(())
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2469#discussion_r4602602700
    #[test]
    fn playback_proxy_attached_before_native_playback_is_rejected() -> Result<(), &'static str> {
        let mut connector = default_connector()?;
        assert!(attach_pipe_proxy(
            &mut connector,
            ironrdp::rdpsnd::client::DVC_CHANNEL_NAME
        ));
        let playback = NativeAudio::new(true, false, "", "", 0).map_err(|_| "audio settings")?;

        assert!(connector.with_native_audio(&playback).is_err());
        Ok(())
    }
}
