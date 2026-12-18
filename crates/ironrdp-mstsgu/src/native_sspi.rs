//! The Windows SSPI backend of the gateway authentication.

use sspi::ClientRequestFlags;

use crate::Error;
#[cfg(all(windows, feature = "native-sspi"))]
use crate::GwErrorExt as _;

/// The security package of a [`NativeContext`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum NativePackage {
    Ntlm,
    Negotiate,
    Kerberos,
}

/// The credentials of a [`NativeContext`].
#[derive(Clone, Copy)]
#[cfg_attr(
    not(all(windows, feature = "native-sspi")),
    expect(dead_code, reason = "builds without the Windows SSPI read no credentials")
)]
pub(crate) enum NativeIdentity<'a> {
    Password { username: &'a str, password: &'a str },
    SmartCard { certificate: &'a [u8], pin: &'a str },
}

/// A Windows SSPI client context.
///
/// Builds without the `native-sspi` feature on Windows cannot create one.
pub(crate) struct NativeContext(Inner);

#[cfg(all(windows, feature = "native-sspi"))]
type Inner = ironrdp_sspi_native::ClientContext;

#[cfg(not(all(windows, feature = "native-sspi")))]
enum Inner {}

#[cfg(not(all(windows, feature = "native-sspi")))]
pub(crate) fn unavailable() -> Error {
    Error::new(
        "Windows SSPI requires the native-sspi feature on Windows",
        crate::GwErrorKind::UnsupportedFeature,
    )
}

impl NativeContext {
    pub(crate) fn new(
        package: NativePackage,
        identity: NativeIdentity<'_>,
        target_name: Option<&str>,
        requirements: ClientRequestFlags,
    ) -> Result<Self, Error> {
        #[cfg(all(windows, feature = "native-sspi"))]
        {
            use ironrdp_sspi_native::{ClientContext, ClientIdentity, Package};

            let package = match package {
                NativePackage::Ntlm => Package::Ntlm,
                NativePackage::Negotiate => Package::Negotiate,
                NativePackage::Kerberos => Package::Kerberos,
            };
            let identity = match identity {
                NativeIdentity::Password { username, password } => ClientIdentity::Password {
                    username,
                    domain: None,
                    password,
                },
                NativeIdentity::SmartCard { certificate, pin } => ClientIdentity::SmartCard { certificate, pin },
            };
            ClientContext::new(package, identity, target_name, requirements)
                .map(Self)
                .map_err(|error| Error::custom("prepare Windows SSPI credentials", error))
        }

        #[cfg(not(all(windows, feature = "native-sspi")))]
        {
            let _ = (package, identity, target_name, requirements);
            Err(unavailable())
        }
    }

    /// Binds the tokens to the TLS connection they are sent on, whose `tls-server-end-point` binding is `binding`.
    ///
    /// Call it before the first [`initialize`](Self::initialize) call.
    pub(crate) fn set_channel_binding(&mut self, binding: &[u8]) -> Result<(), Error> {
        #[cfg(all(windows, feature = "native-sspi"))]
        {
            self.0
                .set_channel_binding(binding)
                .map_err(|error| Error::custom("bind Windows SSPI to the TLS connection", error))
        }

        #[cfg(not(all(windows, feature = "native-sspi")))]
        {
            let _ = binding;
            match self.0 {}
        }
    }

    /// Returns the next token for the server and whether the context is established.
    pub(crate) fn initialize(&mut self, input: Option<&[u8]>) -> Result<(Vec<u8>, bool), Error> {
        #[cfg(all(windows, feature = "native-sspi"))]
        {
            let step = self
                .0
                .initialize(input)
                .map_err(|error| Error::custom("initialize Windows SSPI security context", error))?;
            Ok((step.token, step.complete))
        }

        #[cfg(not(all(windows, feature = "native-sspi")))]
        {
            let _ = input;
            match self.0 {}
        }
    }

    pub(crate) fn make_signature(&mut self, data: &[u8], sequence_number: u32) -> Result<Vec<u8>, Error> {
        #[cfg(all(windows, feature = "native-sspi"))]
        {
            self.0
                .make_signature(data, sequence_number)
                .map_err(|error| Error::custom("sign with Windows SSPI", error))
        }

        #[cfg(not(all(windows, feature = "native-sspi")))]
        {
            let _ = (data, sequence_number);
            match self.0 {}
        }
    }

    pub(crate) fn verify_signature(
        &mut self,
        data: &[u8],
        signature: &[u8],
        sequence_number: u32,
    ) -> Result<(), Error> {
        #[cfg(all(windows, feature = "native-sspi"))]
        {
            self.0
                .verify_signature(data, signature, sequence_number)
                .map_err(|error| Error::custom("verify with Windows SSPI", error))
        }

        #[cfg(not(all(windows, feature = "native-sspi")))]
        {
            let _ = (data, signature, sequence_number);
            match self.0 {}
        }
    }
}
