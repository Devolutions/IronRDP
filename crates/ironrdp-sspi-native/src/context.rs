use core::hash::{Hash as _, Hasher as _};
use core::{fmt, ptr};
use std::hash::DefaultHasher;
use std::sync::{Mutex, PoisonError};

use num_traits::FromPrimitive as _;
use sha1::{Digest as _, Sha1};
use sspi::{ClientRequestFlags, Error, ErrorKind, Username, UsernameParts};
use tracing::{debug, trace};
use windows::Win32::Foundation::{SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED};
use windows::Win32::Security::Authentication::Identity::{
    AcquireCredentialsHandleW, CompleteAuthToken, DecryptMessage, DeleteSecurityContext, EncryptMessage,
    FreeContextBuffer, FreeCredentialsHandle, ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_FLAGS, ISC_RET_CONFIDENTIALITY,
    ISC_RET_INTEGRITY, InitializeSecurityContextW, MakeSignature, QueryContextAttributesW, SEC_WINNT_AUTH_IDENTITY_EXW,
    SEC_WINNT_AUTH_IDENTITY_VERSION, SECBUFFER_CHANNEL_BINDINGS, SECBUFFER_DATA, SECBUFFER_EMPTY, SECBUFFER_PADDING,
    SECBUFFER_STREAM, SECBUFFER_TOKEN, SECBUFFER_VERSION, SECPKG_ATTR_NEGOTIATION_INFO, SECPKG_ATTR_SIZES,
    SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP, SecBuffer, SecBufferDesc, SecPkgContext_NegotiationInfoW,
    SecPkgContext_Sizes, VerifySignature,
};
use windows::Win32::Security::Credentials::{
    CERT_CREDENTIAL_INFO, CertCredential, CredFree, CredMarshalCredentialW, SecHandle,
};
use windows::core::{HRESULT, PWSTR, w};
use zeroize::Zeroizing;

/// `SEC_WINNT_AUTH_IDENTITY_UNICODE`: the strings of an authentication identity are UTF-16.
const SEC_WINNT_AUTH_IDENTITY_UNICODE: u32 = 0x2;

/// Locks that serialize the handshakes of each identity.
///
/// Windows fails concurrent NTLM handshakes that supply the same credentials, rejecting a valid challenge with
/// `SEC_E_INVALID_TOKEN`, while handshakes with different credentials do not interfere.
/// Identities hash onto a few locks, so that a handshake waits only on those sharing its lock, such as a Kerberos
/// handshake of the same user waiting on the KDC.
static HANDSHAKE_LOCKS: [Mutex<()>; 16] = [const { Mutex::new(()) }; 16];

/// The security package a [`ClientContext`] authenticates with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Package {
    /// NTLM alone.
    Ntlm,
    /// SPNEGO, which uses Kerberos when Windows finds a KDC that knows the target and NTLM otherwise.
    Negotiate,
    /// SPNEGO restricted to Kerberos.
    Kerberos,
}

/// The credentials a [`ClientContext`] authenticates with.
#[derive(Clone, Copy)]
pub enum ClientIdentity<'a> {
    /// A user name and its password.
    ///
    /// The user name is a down-level logon name (`DOMAIN\user`), a user principal name (`user@realm`), or an account
    /// name that `domain` qualifies.
    Password {
        username: &'a str,
        domain: Option<&'a str>,
        /// INVARIANT: `Debug` output redacts this field.
        password: &'a str,
    },
    /// A certificate whose private key a smart card holds, and the PIN that unlocks it.
    ///
    /// Windows looks the certificate up by its SHA-1 thumbprint in the user's personal certificate store,
    /// where the smart card's minidriver publishes it, so authentication uses Kerberos with PKINIT.
    SmartCard {
        /// The DER-encoded X.509 certificate.
        certificate: &'a [u8],
        /// INVARIANT: `Debug` output redacts this field.
        pin: &'a str,
    },
}

impl fmt::Debug for ClientIdentity<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password { username, domain, .. } => f
                .debug_struct("Password")
                .field("username", username)
                .field("domain", domain)
                .field("password", &"<redacted>")
                .finish(),
            Self::SmartCard { certificate, .. } => f
                .debug_struct("SmartCard")
                .field("certificate_len", &certificate.len())
                .field("pin", &"<redacted>")
                .finish(),
        }
    }
}

/// The token one [`ClientContext::initialize`] call produced.
#[derive(Debug)]
pub struct InitializeStep {
    /// The token for the server, which may be empty.
    pub token: Vec<u8>,
    /// Whether the context is established, so that the server sends no further token.
    pub complete: bool,
}

/// The client side of a Windows SSPI security context, as `InitializeSecurityContextW` drives it.
///
/// The context owns its credentials and security context handles and releases them when dropped.
/// [`initialize`](Self::initialize) may wait for a KDC, a smart card, or another handshake of the same identity, so an
/// asynchronous caller runs it where blocking is acceptable.
pub struct ClientContext {
    credentials: Credentials,
    context: Option<SecHandle>,
    /// INVARIANT: every `AcquireCredentialsHandleW`, `InitializeSecurityContextW`, and `CompleteAuthToken` call for
    /// this identity runs while holding this lock, one of [`HANDSHAKE_LOCKS`].
    handshake_lock: &'static Mutex<()>,
    package: Package,
    requirements: ClientRequestFlags,
    /// The service principal name, null-terminated.
    target_name: Option<Vec<u16>>,
    /// The `SEC_CHANNEL_BINDINGS` structure of every `InitializeSecurityContextW` call.
    channel_bindings: Option<Vec<u8>>,
    established: Option<Established>,
}

/// The credentials of a [`ClientContext`], which its first `initialize` call acquires.
enum Credentials {
    /// Acquiring the handle takes the handshake lock, so it waits for the first `initialize` call.
    Pending(AuthData),
    Acquired(SecHandle),
}

#[derive(Clone, Copy)]
struct Established {
    sizes: SecPkgContext_Sizes,
    kerberos: bool,
}

impl fmt::Debug for ClientContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientContext")
            .field("package", &self.package)
            .field("requirements", &self.requirements)
            .field(
                "target_name",
                &self
                    .target_name
                    .as_deref()
                    .map(|name| String::from_utf16_lossy(name.strip_suffix(&[0]).unwrap_or(name))),
            )
            .field("established", &self.established.is_some())
            .field("kerberos", &self.kerberos())
            .finish_non_exhaustive()
    }
}

impl ClientContext {
    /// Prepares `identity`'s credentials for `package`.
    ///
    /// It makes no SSPI call, so it never waits for another handshake; the first [`initialize`](Self::initialize) call
    /// acquires the credentials.
    /// `target_name` is the service principal name of the server, such as `TERMSRV/server.example.com`.
    /// `requirements` are the `ISC_REQ_*` flags of every `InitializeSecurityContextW` call.
    pub fn new(
        package: Package,
        identity: ClientIdentity<'_>,
        target_name: Option<&str>,
        requirements: ClientRequestFlags,
    ) -> sspi::Result<Self> {
        // UNTESTED: `new` makes no SSPI call, so it never waits for another handshake of the same identity.
        // Asynchronous drivers construct contexts on their executor, so an SSPI call added here belongs in `initialize`.
        let auth_data = AuthData::new(identity, package)?;
        let handshake_lock = auth_data.handshake_lock();

        Ok(Self {
            credentials: Credentials::Pending(auth_data),
            context: None,
            handshake_lock,
            package,
            requirements: requirements - ClientRequestFlags::ALLOCATE_MEMORY,
            target_name: target_name.map(|name| name.encode_utf16().chain(core::iter::once(0)).collect()),
            channel_bindings: None,
            established: None,
        })
    }

    /// Binds the tokens to the channel they are sent on, such as a TLS connection.
    ///
    /// `application_data` is the channel binding with its unique prefix, such as [`tls-server-end-point:`] followed by
    /// the certificate hash.
    /// It fails after the first [`initialize`](Self::initialize) call, because Kerberos sends the binding in its first
    /// token.
    ///
    /// [`tls-server-end-point:`]: https://www.rfc-editor.org/rfc/rfc5929#section-4
    pub fn set_channel_binding(&mut self, application_data: &[u8]) -> sspi::Result<()> {
        if self.context.is_some() {
            return Err(Error::new(
                ErrorKind::OutOfSequence,
                "channel binding must be set before the first token",
            ));
        }
        self.channel_bindings = Some(sec_channel_bindings(application_data)?);
        Ok(())
    }

    /// Processes the server's token, or `None` before the first one.
    pub fn initialize(&mut self, input: Option<&[u8]>) -> sspi::Result<InitializeStep> {
        if self.established.is_some() {
            return Err(Error::new(
                ErrorKind::OutOfSequence,
                "Windows security context is already established",
            ));
        }
        let mut input_token = input.unwrap_or_default().to_vec();
        let mut input_buffers = Vec::with_capacity(3);
        if input.is_some() {
            input_buffers.push(buffer(SECBUFFER_TOKEN, &mut input_token)?);
            input_buffers.push(SecBuffer {
                BufferType: SECBUFFER_EMPTY,
                ..SecBuffer::default()
            });
        }
        // UNTESTED: the first call passes the binding too, because Kerberos sends it in its first token, while NTLM sends
        // it in its second.
        // When changing this, sign in with Kerberos to a gateway that enforces Extended Protection for Authentication.
        if let Some(channel_bindings) = &mut self.channel_bindings {
            input_buffers.push(buffer(SECBUFFER_CHANNEL_BINDINGS, channel_bindings)?);
        }
        let input_desc = descriptor(&mut input_buffers);
        let mut output_buffer = SecBuffer {
            BufferType: SECBUFFER_TOKEN,
            ..SecBuffer::default()
        };
        let mut output_desc = descriptor(core::slice::from_mut(&mut output_buffer));
        let mut attributes = 0;
        let mut new_context = self.context.unwrap_or_default();
        let handshake = self.handshake_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let credentials = self.acquired_credentials()?;

        // SAFETY: the handles are valid, every descriptor points to buffers that live through the call, and SSPI
        // allocates the output token because of ISC_REQ_ALLOCATE_MEMORY.
        let status = unsafe {
            InitializeSecurityContextW(
                Some(&credentials),
                self.context.as_ref().map(ptr::from_ref),
                self.target_name.as_ref().map(|name| name.as_ptr()),
                ISC_REQ_FLAGS(self.requirements.bits()) | ISC_REQ_ALLOCATE_MEMORY,
                0,
                SECURITY_NATIVE_DREP,
                (input_desc.cBuffers != 0).then_some(&input_desc),
                0,
                Some(&mut new_context),
                Some(&mut output_desc),
                &mut attributes,
                None,
            )
        };
        let succeeded = matches!(
            status,
            SEC_E_OK | SEC_I_CONTINUE_NEEDED | SEC_I_COMPLETE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE
        );
        if succeeded {
            self.context = Some(new_context);
        }
        let token = if succeeded {
            self.complete_token(status, &output_desc, &output_buffer)
        } else {
            Err(windows_error("initialize Windows security context", status))
        };
        drop(handshake);
        if !output_buffer.pvBuffer.is_null() {
            // SAFETY: SSPI allocated the output token, which nothing references after the copy above.
            if let Err(error) = unsafe { FreeContextBuffer(output_buffer.pvBuffer) } {
                debug!(%error, "Failed to free a Windows security token");
            }
        }
        let token = token?;

        let complete = matches!(status, SEC_E_OK | SEC_I_COMPLETE_NEEDED);
        if complete {
            self.establish(attributes)?;
        }
        trace!(complete, length = token.len(), "Advanced Windows security context");
        Ok(InitializeStep { token, complete })
    }

    /// Whether the context is established.
    pub fn is_complete(&self) -> bool {
        self.established.is_some()
    }

    /// Whether the established context authenticated with Kerberos.
    pub fn kerberos(&self) -> bool {
        self.established.is_some_and(|established| established.kerberos)
    }

    /// Encrypts `plaintext` and returns the security trailer, the encrypted data, and any padding, concatenated.
    pub fn encrypt(&mut self, plaintext: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>> {
        let (context, established) = self.established()?;
        let mut trailer = vec![0; to_usize(established.sizes.cbSecurityTrailer)?];
        let mut data = plaintext.to_vec();
        let mut padding = vec![0; to_usize(established.sizes.cbBlockSize)?];
        let mut buffers = [
            buffer(SECBUFFER_TOKEN, &mut trailer)?,
            buffer(SECBUFFER_DATA, &mut data)?,
            buffer(SECBUFFER_PADDING, &mut padding)?,
        ];
        let desc = descriptor(&mut buffers);
        // SAFETY: the context is established and the buffers live through the call.
        let status = unsafe { EncryptMessage(context, 0, &desc, sequence_number) };
        if status != SEC_E_OK {
            return Err(windows_error("encrypt with the Windows security context", status));
        }
        let mut sealed = buffer_contents(&trailer, &buffers[0], SECBUFFER_TOKEN)?.to_vec();
        sealed.extend_from_slice(buffer_contents(&data, &buffers[1], SECBUFFER_DATA)?);
        sealed.extend_from_slice(buffer_contents(&padding, &buffers[2], SECBUFFER_PADDING)?);
        Ok(sealed)
    }

    /// Decrypts a message the server's context sealed as [`encrypt`](Self::encrypt) does.
    pub fn decrypt(&mut self, sealed: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>> {
        let (context, _) = self.established()?;
        let mut sealed = Zeroizing::new(sealed.to_vec());
        // A stream buffer lets the package find its own trailer, whose length varies with the package.
        let mut buffers = [
            buffer(SECBUFFER_STREAM, &mut sealed)?,
            SecBuffer {
                BufferType: SECBUFFER_DATA,
                ..SecBuffer::default()
            },
        ];
        let desc = descriptor(&mut buffers);
        let mut quality = 0;
        // SAFETY: the context is established, and SSPI decrypts within `sealed` and points the data buffer into it.
        let status = unsafe { DecryptMessage(context, &desc, sequence_number, Some(&mut quality)) };
        if status != SEC_E_OK {
            return Err(windows_error("decrypt with the Windows security context", status));
        }
        if quality != 0 {
            return Err(Error::new(
                ErrorKind::MessageAltered,
                format!(
                    "Windows security context returned an unencrypted message (quality of protection {quality:#010x})"
                ),
            ));
        }
        Ok(buffer_contents(&sealed, &buffers[1], SECBUFFER_DATA)?.to_vec())
    }

    /// Computes the signature of `data`.
    pub fn make_signature(&mut self, data: &[u8], sequence_number: u32) -> sspi::Result<Vec<u8>> {
        let (context, established) = self.established()?;
        let mut data = data.to_vec();
        let mut signature = vec![0; to_usize(established.sizes.cbMaxSignature)?];
        let mut buffers = [
            buffer(SECBUFFER_DATA, &mut data)?,
            buffer(SECBUFFER_TOKEN, &mut signature)?,
        ];
        let desc = descriptor(&mut buffers);
        // SAFETY: the context is established and the buffers live through the call.
        unsafe { MakeSignature(context, 0, &desc, sequence_number) }
            .map_err(|error| windows_error("sign with the Windows security context", error.code()))?;
        Ok(buffer_contents(&signature, &buffers[1], SECBUFFER_TOKEN)?.to_vec())
    }

    /// Verifies the signature the server's context computed over `data`.
    pub fn verify_signature(&mut self, data: &[u8], signature: &[u8], sequence_number: u32) -> sspi::Result<()> {
        let (context, _) = self.established()?;
        let mut data = data.to_vec();
        let mut signature = signature.to_vec();
        let mut buffers = [
            buffer(SECBUFFER_DATA, &mut data)?,
            buffer(SECBUFFER_TOKEN, &mut signature)?,
        ];
        let desc = descriptor(&mut buffers);
        // SAFETY: the context is established and the buffers live through the call.
        unsafe { VerifySignature(context, &desc, sequence_number) }
            .map_err(|error| windows_error("verify with the Windows security context", error.code()))?;
        Ok(())
    }

    fn established(&self) -> sspi::Result<(&SecHandle, Established)> {
        match (&self.context, self.established) {
            (Some(context), Some(established)) => Ok((context, established)),
            _ => Err(Error::new(
                ErrorKind::OutOfSequence,
                "Windows security context is not established",
            )),
        }
    }

    /// The credentials handle, acquired on first use.
    ///
    /// The caller holds the handshake lock.
    fn acquired_credentials(&mut self) -> sspi::Result<SecHandle> {
        let auth_data = match &mut self.credentials {
            Credentials::Acquired(credentials) => return Ok(*credentials),
            Credentials::Pending(auth_data) => auth_data,
        };
        let auth_identity = auth_data.identity()?;
        let package_name = match self.package {
            Package::Ntlm => w!("NTLM"),
            Package::Negotiate | Package::Kerberos => w!("Negotiate"),
        };
        let mut credentials = SecHandle::default();
        // SAFETY: `auth_identity` points into `auth_data`, which outlives the call, and `credentials` is writable.
        unsafe {
            AcquireCredentialsHandleW(
                None,
                package_name,
                SECPKG_CRED_OUTBOUND,
                None,
                Some(ptr::from_ref(&auth_identity).cast()),
                None,
                None,
                &mut credentials,
                None,
            )
        }
        .map_err(|error| windows_error("acquire Windows credentials", error.code()))?;
        debug!(package = ?self.package, "Acquired Windows SSPI credentials");
        self.credentials = Credentials::Acquired(credentials);
        Ok(credentials)
    }

    /// Completes the output token when the package asks for it, and copies it.
    fn complete_token(&self, status: HRESULT, desc: &SecBufferDesc, output: &SecBuffer) -> sspi::Result<Vec<u8>> {
        if matches!(status, SEC_I_COMPLETE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE) {
            let context = self.context.as_ref().expect("a successful call sets the context");
            // SAFETY: the context is valid and the descriptor points to the token SSPI just produced.
            unsafe { CompleteAuthToken(context, desc) }
                .map_err(|error| windows_error("complete the Windows security token", error.code()))?;
        }
        if output.cbBuffer == 0 || output.pvBuffer.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: SSPI allocated `cbBuffer` bytes at `pvBuffer` for the output token.
        let token = unsafe { core::slice::from_raw_parts(output.pvBuffer.cast::<u8>(), to_usize(output.cbBuffer)?) };
        Ok(token.to_vec())
    }

    fn establish(&mut self, attributes: u32) -> sspi::Result<()> {
        for (requirement, attribute) in [
            (ClientRequestFlags::INTEGRITY, ISC_RET_INTEGRITY),
            (ClientRequestFlags::CONFIDENTIALITY, ISC_RET_CONFIDENTIALITY),
        ] {
            if self.requirements.contains(requirement) && attributes & attribute == 0 {
                return Err(Error::new(
                    ErrorKind::UnsupportedFunction,
                    format!("Windows security context lacks the requested {requirement:?}"),
                ));
            }
        }
        let context = self.context.as_ref().expect("a successful call sets the context");
        let mut sizes = SecPkgContext_Sizes::default();
        // SAFETY: `sizes` is the output structure of SECPKG_ATTR_SIZES.
        unsafe { QueryContextAttributesW(context, SECPKG_ATTR_SIZES, ptr::from_mut(&mut sizes).cast()) }
            .map_err(|error| windows_error("query the Windows security context sizes", error.code()))?;
        let kerberos = match self.package {
            Package::Ntlm => false,
            Package::Negotiate | Package::Kerberos => negotiated_kerberos(context).unwrap_or_else(|error| {
                debug!(%error, "Failed to identify the negotiated Windows security package");
                false
            }),
        };
        debug!(package = ?self.package, kerberos, "Established Windows security context");
        self.established = Some(Established { sizes, kerberos });
        Ok(())
    }
}

impl Drop for ClientContext {
    fn drop(&mut self) {
        if let Some(context) = self.context.as_ref() {
            // SAFETY: this object owns the context handle, established or not.
            let _ = unsafe { DeleteSecurityContext(context) };
        }
        if let Credentials::Acquired(credentials) = &self.credentials {
            // SAFETY: this object owns the credentials handle.
            let _ = unsafe { FreeCredentialsHandle(credentials) };
        }
    }
}

/// The strings of a `SEC_WINNT_AUTH_IDENTITY_EXW`, null-terminated.
struct AuthData {
    user: Vec<u16>,
    domain: Vec<u16>,
    password: Zeroizing<Vec<u16>>,
    package_list: Vec<u16>,
}

impl AuthData {
    fn new(identity: ClientIdentity<'_>, package: Package) -> sspi::Result<Self> {
        let (user, domain, password) = match identity {
            ClientIdentity::Password {
                username,
                domain,
                password,
            } => {
                let username = Username::new(username, domain)
                    .map_err(|error| Error::new(ErrorKind::InvalidParameter, format!("invalid user name: {error}")))?;
                let (user, domain) = match username.parts() {
                    UsernameParts::UserPrincipalName(parts) => (wide(parts.upn()), wide("")),
                    UsernameParts::DownLevelLogonName(parts) => (
                        wide(parts.account_name()),
                        wide(parts.netbios_domain().unwrap_or_default()),
                    ),
                };
                (user, domain, password)
            }
            // UNTESTED: Windows maps the marshaled certificate credential to the card's private key only when the card's
            // minidriver publishes the same certificate in the user's personal store, which no test environment has.
            // When changing this, sign in with a physical or virtual smart card against a domain controller.
            ClientIdentity::SmartCard { certificate, pin } => (marshal_certificate(certificate)?, wide(""), pin),
        };
        // UNTESTED: the package list keeps Negotiate from falling back to NTLM, which needs a reachable KDC to observe.
        // When changing it, check against a domain controller that a target without a service principal name fails.
        let package_list = match package {
            Package::Ntlm | Package::Negotiate => wide(""),
            Package::Kerberos => wide("Kerberos"),
        };
        Ok(Self {
            user,
            domain,
            password: Zeroizing::new(wide(password)),
            package_list,
        })
    }

    /// The lock of [`HANDSHAKE_LOCKS`] for this identity, regardless of letter case.
    fn handshake_lock(&self) -> &'static Mutex<()> {
        let mut hasher = DefaultHasher::new();
        for part in [&self.user, &self.domain] {
            String::from_utf16_lossy(part).to_lowercase().hash(&mut hasher);
        }
        &HANDSHAKE_LOCKS[usize::from(hasher.finish().to_le_bytes()[0]) % HANDSHAKE_LOCKS.len()]
    }

    /// The identity, which points into `self`.
    fn identity(&mut self) -> sspi::Result<SEC_WINNT_AUTH_IDENTITY_EXW> {
        Ok(SEC_WINNT_AUTH_IDENTITY_EXW {
            Version: SEC_WINNT_AUTH_IDENTITY_VERSION,
            // The in-memory size of the structure, as SSPI expects.
            Length: u32::try_from(size_of::<SEC_WINNT_AUTH_IDENTITY_EXW>()).expect("the structure is small"),
            UserLength: wide_length(&self.user)?,
            User: self.user.as_mut_ptr(),
            DomainLength: wide_length(&self.domain)?,
            Domain: self.domain.as_mut_ptr(),
            PasswordLength: wide_length(&self.password)?,
            Password: self.password.as_mut_ptr(),
            Flags: SEC_WINNT_AUTH_IDENTITY_UNICODE,
            PackageListLength: wide_length(&self.package_list)?,
            PackageList: self.package_list.as_mut_ptr(),
        })
    }
}

/// Builds the [`SEC_CHANNEL_BINDINGS`] structure of `application_data`, without initiator and acceptor addresses.
///
/// [`SEC_CHANNEL_BINDINGS`]: https://learn.microsoft.com/en-us/windows/win32/api/sspi/ns-sspi-sec_channel_bindings
fn sec_channel_bindings(application_data: &[u8]) -> sspi::Result<Vec<u8>> {
    const FIXED_PART_SIZE: u32 = 4 /* dwInitiatorAddrType */
        + 4 /* cbInitiatorLength */
        + 4 /* dwInitiatorOffset */
        + 4 /* dwAcceptorAddrType */
        + 4 /* cbAcceptorLength */
        + 4 /* dwAcceptorOffset */
        + 4 /* cbApplicationDataLength */
        + 4 /* dwApplicationDataOffset */;

    let length = u32::try_from(application_data.len())
        .map_err(|_| Error::new(ErrorKind::InvalidParameter, "channel binding is too long"))?;
    let mut bindings: Vec<u8> = [
        0,               // dwInitiatorAddrType
        0,               // cbInitiatorLength
        0,               // dwInitiatorOffset
        0,               // dwAcceptorAddrType
        0,               // cbAcceptorLength
        0,               // dwAcceptorOffset
        length,          // cbApplicationDataLength
        FIXED_PART_SIZE, // dwApplicationDataOffset
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    bindings.extend_from_slice(application_data);
    Ok(bindings)
}

/// Returns the user name that names the certificate credential `certificate`.
///
/// See [CredMarshalCredentialW function].
///
/// [CredMarshalCredentialW function]: https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credmarshalcredentialw
fn marshal_certificate(certificate: &[u8]) -> sspi::Result<Vec<u16>> {
    let info = CERT_CREDENTIAL_INFO {
        cbSize: 4 /* cbSize */ + 20, /* rgbHashOfCert */
        rgbHashOfCert: Sha1::digest(certificate).into(),
    };
    let mut marshaled = PWSTR::null();
    // SAFETY: `info` is a valid CERT_CREDENTIAL_INFO and `marshaled` receives the string the function allocates.
    unsafe { CredMarshalCredentialW(CertCredential, ptr::from_ref(&info).cast(), &mut marshaled) }
        .map_err(|error| windows_error("marshal the smart card certificate", error.code()))?;
    // SAFETY: on success, `marshaled` is a null-terminated string.
    let user = unsafe { marshaled.as_wide() }
        .iter()
        .copied()
        .chain(core::iter::once(0))
        .collect();
    // SAFETY: the function allocated the string, which nothing references after the copy above.
    unsafe { CredFree(marshaled.0.cast_const().cast()) };
    Ok(user)
}

/// Reports whether SPNEGO selected Kerberos.
fn negotiated_kerberos(context: &SecHandle) -> sspi::Result<bool> {
    /// `RPC_C_AUTHN_GSS_KERBEROS`, the RPC identifier of the Kerberos package ([\[MS-RPCE\] 2.2.1.1.7]).
    ///
    /// [\[MS-RPCE\] 2.2.1.1.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rpce/d4097450-c62f-484b-872f-ddf59a7a0d36
    const RPC_C_AUTHN_GSS_KERBEROS: u16 = 16;

    let mut info = SecPkgContext_NegotiationInfoW::default();
    // SAFETY: `info` is the output structure of SECPKG_ATTR_NEGOTIATION_INFO.
    unsafe { QueryContextAttributesW(context, SECPKG_ATTR_NEGOTIATION_INFO, ptr::from_mut(&mut info).cast()) }
        .map_err(|error| windows_error("query the negotiated Windows security package", error.code()))?;
    if info.PackageInfo.is_null() {
        return Err(Error::new(
            ErrorKind::InternalError,
            "Windows did not report the negotiated security package",
        ));
    }
    // SAFETY: SSPI returned a package description that stays valid until it is freed below.
    let rpc_id = unsafe { (*info.PackageInfo).wRPCID };
    // SAFETY: SSPI allocated the package description for this query and nothing else references it.
    if let Err(error) = unsafe { FreeContextBuffer(info.PackageInfo.cast()) } {
        debug!(%error, "Failed to free the negotiated Windows security package description");
    }
    Ok(rpc_id == RPC_C_AUTHN_GSS_KERBEROS)
}

/// The sspi error for a failed Windows SSPI call, with the same SEC_E code when sspi knows it.
fn windows_error(operation: &str, status: HRESULT) -> Error {
    let kind = ErrorKind::from_u32(status.0.cast_unsigned()).unwrap_or(ErrorKind::InternalError);
    Error::new(
        kind,
        format!("failed to {operation}: {}", windows::core::Error::from_hresult(status)),
    )
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(core::iter::once(0)).collect()
}

/// The length of a null-terminated UTF-16 string, without its terminator.
fn wide_length(value: &[u16]) -> sspi::Result<u32> {
    u32::try_from(value.len() - 1).map_err(|_| Error::new(ErrorKind::InvalidParameter, "credential is too long"))
}

fn to_usize(value: u32) -> sspi::Result<usize> {
    usize::try_from(value).map_err(|_| Error::new(ErrorKind::InternalError, "Windows SSPI size does not fit usize"))
}

fn buffer(kind: u32, bytes: &mut [u8]) -> sspi::Result<SecBuffer> {
    Ok(SecBuffer {
        BufferType: kind,
        cbBuffer: u32::try_from(bytes.len())
            .map_err(|_| Error::new(ErrorKind::InvalidParameter, "Windows SSPI buffer is too large"))?,
        pvBuffer: bytes.as_mut_ptr().cast(),
    })
}

fn descriptor(buffers: &mut [SecBuffer]) -> SecBufferDesc {
    SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: u32::try_from(buffers.len()).expect("SSPI buffer counts are small"),
        pBuffers: buffers.as_mut_ptr(),
    }
}

/// The bytes `buffer` describes, which must lie within `storage`.
fn buffer_contents<'a>(storage: &'a [u8], buffer: &SecBuffer, kind: u32) -> sspi::Result<&'a [u8]> {
    let invalid = |reason: &str| Error::new(ErrorKind::InternalError, format!("Windows SSPI returned {reason}"));
    if buffer.BufferType != kind {
        return Err(invalid("an unexpected buffer type"));
    }
    if buffer.cbBuffer == 0 {
        return Ok(&[]);
    }
    let offset = buffer
        .pvBuffer
        .addr()
        .checked_sub(storage.as_ptr().addr())
        .ok_or_else(|| invalid("a pointer outside its buffer"))?;
    let end = offset
        .checked_add(to_usize(buffer.cbBuffer)?)
        .ok_or_else(|| invalid("an overflowing buffer range"))?;
    storage
        .get(offset..end)
        .ok_or_else(|| invalid("a range outside its buffer"))
}
