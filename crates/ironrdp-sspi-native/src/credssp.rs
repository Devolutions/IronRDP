use ironrdp_connector::credssp::{
    CredsspAuth, CredsspClientRequest, CredsspSecurityContext, CredsspSecurityProvider, CredsspSecurityStep,
    KdcResolution,
};
use ironrdp_connector::{Credentials, SmartCardIdentity, SmartCardKey};
use sspi::{ClientRequestFlags, Error, ErrorKind};
use tracing::warn;

use crate::{ClientContext, ClientIdentity, Package};

/// Authenticates CredSSP with the Windows SSPI instead of sspi.
///
/// [`CredsspAuth::Ntlm`] uses the NTLM package, [`CredsspAuth::Negotiate`] the Negotiate package, and
/// [`CredsspAuth::Kerberos`] the Negotiate package restricted to Kerberos.
/// Windows locates the KDC itself, so a KDC URL or IAKerb in the Kerberos configuration is ignored.
///
/// A smart card authenticates with Kerberos whatever the requested packages, through the certificate that its
/// minidriver publishes in the user's personal certificate store; an emulated smart card is not supported.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSspi;

impl CredsspSecurityProvider for WindowsSspi {
    fn client_context(&self, request: &CredsspClientRequest<'_>) -> sspi::Result<Box<dyn CredsspSecurityContext>> {
        let (package, kerberos_config) = match request.auth {
            CredsspAuth::Ntlm => (Package::Ntlm, None),
            CredsspAuth::Negotiate(config) => (Package::Negotiate, config.as_ref()),
            CredsspAuth::Kerberos(config) => (Package::Kerberos, config.as_ref()),
            _ => {
                return Err(Error::new(
                    ErrorKind::UnsupportedFunction,
                    "Windows SSPI does not support the requested CredSSP security packages",
                ));
            }
        };
        if let Some(config) = kerberos_config
            && !matches!(config.kdc_resolution, KdcResolution::KdcUrl(None))
        {
            warn!(
                ?config,
                "Windows SSPI locates the KDC itself and ignores the KDC configuration"
            );
        }
        let (package, identity) = match request.credentials {
            Credentials::UsernamePassword { username, password } => (
                package,
                ClientIdentity::Password {
                    username,
                    domain: request.domain,
                    password,
                },
            ),
            Credentials::SmartCard {
                pin,
                config:
                    Some(SmartCardIdentity {
                        certificate,
                        key: SmartCardKey::Device(_),
                        ..
                    }),
            } => (Package::Kerberos, ClientIdentity::SmartCard { certificate, pin }),
            Credentials::SmartCard { .. } => {
                return Err(Error::new(
                    ErrorKind::UnsupportedFunction,
                    "Windows SSPI supports only smart card devices",
                ));
            }
        };
        let context = ClientContext::new(
            package,
            identity,
            Some(request.target_name),
            ClientRequestFlags::MUTUAL_AUTH
                | ClientRequestFlags::USE_SESSION_KEY
                | ClientRequestFlags::INTEGRITY
                | ClientRequestFlags::CONFIDENTIALITY,
        )?;
        Ok(Box::new(CredsspContext(context)))
    }
}

#[derive(Debug)]
struct CredsspContext(ClientContext);

impl CredsspSecurityContext for CredsspContext {
    fn initialize(&mut self, input: Option<&[u8]>) -> sspi::Result<CredsspSecurityStep> {
        let step = self.0.initialize(input)?;
        Ok(if step.complete {
            CredsspSecurityStep::Complete(step.token)
        } else {
            CredsspSecurityStep::Continue(step.token)
        })
    }

    fn encrypt(&mut self, plaintext: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>> {
        self.0.encrypt(plaintext, sequence_number)
    }

    fn decrypt(&mut self, ciphertext: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>> {
        self.0.decrypt(ciphertext, sequence_number)
    }

    fn kerberos(&self) -> bool {
        self.0.kerberos()
    }
}
