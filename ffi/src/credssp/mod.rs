#![allow(clippy::needless_lifetimes)] // Diplomat requires lifetimes
pub mod network;

/// The backend CredSSP authenticates with unless `ClientConnector::set_sspi_backend` selects another.
pub(crate) fn default_sspi_backend() -> ffi::SspiBackend {
    if cfg!(all(windows, feature = "native-sspi")) {
        ffi::SspiBackend::Windows
    } else {
        ffi::SspiBackend::Sspi
    }
}

pub(crate) fn windows_sspi_unavailable() -> ironrdp::connector::ConnectorError {
    ironrdp::connector::general_err!("the Windows SSPI requires a Windows build with the native-sspi feature")
}

#[diplomat::bridge]
pub mod ffi {

    use ironrdp::connector::ClientConnectorState;

    use super::network::ffi::{ClientState, CredsspProcessGenerator};
    use crate::connector::ffi::{ClientConnector, PduHint};
    use crate::connector::result::ffi::Written;
    use crate::error::ValueConsumedError;
    use crate::error::ffi::IronRdpError;
    use crate::pdu::ffi::WriteBuf;

    #[diplomat::opaque]
    pub struct KerberosConfig(pub ironrdp::connector::credssp::KerberosConfig);

    impl KerberosConfig {
        /// Kerberos with the KDC found from the user's realm, which comes from the domain or the user principal
        /// name in the connector's credentials.
        ///
        /// The client computer name sent to the KDC is the connector's client name.
        pub fn new() -> Box<KerberosConfig> {
            Box::new(KerberosConfig(ironrdp::connector::credssp::KerberosConfig {
                kdc_resolution: ironrdp::connector::credssp::KdcResolution::KdcUrl(None),
                hostname: String::new(),
            }))
        }

        /// Kerberos with an explicit KDC: `tcp://dc.example.com:88`, or a KDC proxy ([MS-KKDCP]) such as
        /// `https://gateway.example.com/KdcProxy`. The .NET transport carries `tcp`, `http` and `https`.
        ///
        /// The client computer name sent to the KDC is the connector's client name.
        ///
        /// [MS-KKDCP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-kkdcp/5bcebb8d-b747-4ee5-9453-428aec1c5c38
        pub fn new_with_kdc_url(kdc_url: &str) -> Result<Box<KerberosConfig>, Box<IronRdpError>> {
            let config =
                ironrdp::connector::credssp::KerberosConfig::new_with_kdc_url(Some(kdc_url.to_owned()), String::new())?;
            if let ironrdp::connector::credssp::KdcResolution::KdcUrl(Some(url)) = &config.kdc_resolution
                && !matches!(url.scheme(), "tcp" | "http" | "https")
            {
                return Err(ironrdp::connector::general_err!("unsupported KDC URL scheme").into());
            }
            Ok(Box::new(KerberosConfig(config)))
        }
    }

    /// The security package CredSSP authenticates with. Paired with an optional [`KerberosConfig`].
    pub enum CredsspPackage {
        /// NTLM only. Takes no Kerberos configuration.
        Ntlm,
        /// SPNEGO, preferring Kerberos and allowing NTLM.
        ///
        /// Without a Kerberos configuration, the KDC is looked up from the user's realm when the exchange starts, and
        /// NTLM is used when none is found. With one, such as [`KerberosConfig::new`], Kerberos is used from the
        /// start, and a KDC that cannot be reached fails the exchange instead of falling back to NTLM. Use
        /// [`CredsspPackage::Kerberos`] to rule out NTLM entirely.
        Negotiate,
        /// SPNEGO restricted to Kerberos: NTLM is never negotiated or used as a fallback. Without a Kerberos
        /// configuration, the KDC is found from the user's realm, as with [`KerberosConfig::new`].
        Kerberos,
    }

    /// The implementation of the security packages that CredSSP authenticates with.
    #[derive(Debug, PartialEq, Eq)]
    pub enum SspiBackend {
        /// The sspi crate, available on every platform.
        Sspi,
        /// The Windows SSPI, available in Windows builds with the `native-sspi` feature.
        ///
        /// Windows locates the KDC itself, so the KDC of a [`KerberosConfig`] is ignored and the exchange makes no
        /// network requests. A smart card must be a device whose minidriver publishes its certificate.
        Windows,
    }

    #[diplomat::opaque_mut]
    pub struct CredsspSequence(Option<ironrdp::connector::credssp::CredsspSequence>);

    #[diplomat::opaque]
    pub struct TsRequest(pub sspi::credssp::TsRequest);

    /// Owns the sequence, and with it any operating-system handles of its security package, until it is taken.
    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct CredsspSequenceInitResult {
        pub credssp_sequence: Option<Box<CredsspSequence>>,
        pub ts_request: Option<Box<TsRequest>>,
    }

    impl CredsspSequenceInitResult {
        pub fn get_credssp_sequence(&mut self) -> Result<Box<CredsspSequence>, Box<IronRdpError>> {
            let Some(credssp_sequence) = self.credssp_sequence.take() else {
                return Err(ValueConsumedError::for_item("credssp_sequence").into());
            };
            Ok(credssp_sequence)
        }

        pub fn get_ts_request(&mut self) -> Result<Box<TsRequest>, Box<IronRdpError>> {
            let Some(ts_request) = self.ts_request.take() else {
                return Err(ValueConsumedError::for_item("ts_request").into());
            };
            Ok(ts_request)
        }
    }

    impl CredsspSequence {
        /// Releases the security context even if the exchange stopped before the server replied.
        /// Dispose the process generator first.
        pub fn dispose(&mut self) {
            self.0 = None;
        }

        fn sequence(&mut self) -> Result<&mut ironrdp::connector::credssp::CredsspSequence, ValueConsumedError> {
            self.0
                .as_mut()
                .ok_or_else(|| ValueConsumedError::for_item("credssp_sequence"))
        }

        pub fn next_pdu_hint<'a>(&'a self) -> Option<Box<PduHint<'a>>> {
            self.0.as_ref()?.next_pdu_hint().map(|hint| Box::new(PduHint(hint)))
        }

        pub fn init(
            connector: &ClientConnector,
            server_name: &str,
            server_public_key: &[u8],
            package: CredsspPackage,
            kerberos_config: Option<&KerberosConfig>,
        ) -> Result<Box<CredsspSequenceInitResult>, Box<IronRdpError>> {
            let sspi_backend = connector.3;
            let Some(connector) = connector.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };

            match connector.state {
                ClientConnectorState::Credssp { selected_protocol } => Self::init_with_selected_protocol(
                    connector,
                    sspi_backend,
                    server_name,
                    server_public_key,
                    selected_protocol,
                    package,
                    kerberos_config,
                ),
                _ => Err(ironrdp::connector::general_err!("invalid connector state for CredSSP sequence").into()),
            }
        }

        /// Init CredSSP with an explicit protocol (pre-X.224 VMConnect front).
        ///
        /// Enforces the same TLS + CredSSP prerequisites as
        /// [`ironrdp_vmconnect::prepare_connector`] / [`ironrdp_vmconnect::connect_front`].
        pub fn init_with_protocol(
            connector: &ClientConnector,
            server_name: &str,
            server_public_key: &[u8],
            selected_protocol: u32,
            package: CredsspPackage,
            kerberos_config: Option<&KerberosConfig>,
        ) -> Result<Box<CredsspSequenceInitResult>, Box<IronRdpError>> {
            let sspi_backend = connector.3;
            let Some(connector) = connector.0.as_ref() else {
                return Err(ValueConsumedError::for_item("connector").into());
            };
            ironrdp_vmconnect::prepare_connector(connector)?;
            let selected_protocol = ironrdp::pdu::nego::SecurityProtocol::from_bits(selected_protocol)
                .ok_or_else(|| ironrdp::connector::general_err!("invalid security protocol"))?;
            Self::init_with_selected_protocol(
                connector,
                sspi_backend,
                server_name,
                server_public_key,
                selected_protocol,
                package,
                kerberos_config,
            )
        }

        fn init_with_selected_protocol(
            connector: &ironrdp::connector::ClientConnector,
            sspi_backend: SspiBackend,
            server_name: &str,
            server_public_key: &[u8],
            selected_protocol: ironrdp::pdu::nego::SecurityProtocol,
            package: CredsspPackage,
            kerberos_config: Option<&KerberosConfig>,
        ) -> Result<Box<CredsspSequenceInitResult>, Box<IronRdpError>> {
            use ironrdp::connector::credssp::CredsspAuth;

            let kerberos_config = kerberos_config.map(|config| ironrdp::connector::credssp::KerberosConfig {
                hostname: connector.config.client_name.clone(),
                ..config.0.clone()
            });
            let auth = match package {
                CredsspPackage::Ntlm if kerberos_config.is_some() => {
                    return Err(
                        ironrdp::connector::general_err!("the NTLM package takes no Kerberos configuration").into(),
                    );
                }
                CredsspPackage::Ntlm => CredsspAuth::Ntlm,
                CredsspPackage::Negotiate => CredsspAuth::Negotiate(kerberos_config),
                CredsspPackage::Kerberos => CredsspAuth::Kerberos(kerberos_config),
            };
            let credentials = connector.config.credentials.clone();
            let domain = connector.config.domain.as_deref();
            let server_name = server_name.into();
            let server_public_key = server_public_key.to_owned();
            let (credssp_sequence, ts_request) = match sspi_backend {
                SspiBackend::Sspi => ironrdp::connector::credssp::CredsspSequence::init(
                    credentials,
                    domain,
                    selected_protocol,
                    server_name,
                    server_public_key,
                    auth,
                )?,
                // UNTESTED: the .NET smoke test stops after the first token and cannot tell which backend produced it.
                // Check a full Windows SSPI sign-in with `native-sspi` when changing this arm.
                #[cfg(all(windows, feature = "native-sspi"))]
                SspiBackend::Windows => ironrdp::connector::credssp::CredsspSequence::init_with_provider(
                    credentials,
                    domain,
                    selected_protocol,
                    server_name,
                    server_public_key,
                    auth,
                    &ironrdp_sspi_native::WindowsSspi,
                )?,
                #[cfg(not(all(windows, feature = "native-sspi")))]
                SspiBackend::Windows => return Err(super::windows_sspi_unavailable().into()),
            };

            Ok(Box::new(CredsspSequenceInitResult {
                credssp_sequence: Some(Box::new(CredsspSequence(Some(credssp_sequence)))),
                ts_request: Some(Box::new(TsRequest(ts_request))),
            }))
        }

        pub fn decode_server_message(&mut self, pdu: &[u8]) -> Result<Option<Box<TsRequest>>, Box<IronRdpError>> {
            let ts_request = self.sequence()?.decode_server_message(pdu)?;
            Ok(ts_request.map(|ts_request| Box::new(TsRequest(ts_request))))
        }

        pub fn process_ts_request<'a>(
            &'a mut self,
            ts_request: &TsRequest,
        ) -> Result<Box<CredsspProcessGenerator<'a>>, Box<IronRdpError>> {
            let ts_request = ts_request.0.clone();
            let generator = self.sequence()?.process_ts_request(ts_request);
            Ok(Box::new(CredsspProcessGenerator(generator)))
        }

        pub fn handle_process_result(
            &mut self,
            client_state: &ClientState,
            buf: &mut WriteBuf,
        ) -> Result<Box<Written>, Box<IronRdpError>> {
            let client_state = client_state.0.clone();
            let written = self.sequence()?.handle_process_result(client_state, &mut buf.0)?;
            Ok(Box::new(Written(written)))
        }
    }
}
