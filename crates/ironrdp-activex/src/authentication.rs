use std::ffi::c_void;
use std::ptr;

use ironrdp_connector::sspi::SmartCardType;
use ironrdp_connector::{SmartCardIdentity, SmartCardKey};
use windows::Win32::Foundation::{E_INVALIDARG, SCARD_E_NO_READERS_AVAILABLE};
use windows::Win32::Security::Credentials::{
    CERT_CREDENTIAL_INFO, CRED_MARSHAL_TYPE, CertCredential, CredFree, CredUnmarshalCredentialW, SCARD_SCOPE_USER,
    SCardEstablishContext, SCardListReadersW, SCardReleaseContext,
};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_HASH, CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_SPEC, CRYPT_INTEGER_BLOB, CRYPT_KEY_PROV_INFO,
    CertCloseStore, CertFindCertificateInStore, CertFreeCertificateContext, CertGetCertificateContextProperty,
    CertOpenSystemStoreW, MS_SMART_CARD_KEY_STORAGE_PROVIDER, NCRYPT_CERTIFICATE_PROPERTY, NCRYPT_HANDLE,
    NCRYPT_KEY_HANDLE, NCRYPT_PROV_HANDLE, NCRYPT_SILENT_FLAG, NCryptFreeObject, NCryptGetProperty, NCryptOpenKey,
    NCryptOpenStorageProvider, X509_ASN_ENCODING,
};
use windows::core::{Error, HRESULT, PCWSTR, PWSTR, Result, w};

/// Resolves the certificate selected by a Windows marshaled certificate credential without exporting its key.
pub(super) fn smart_card_identity(username: &str) -> Result<SmartCardIdentity> {
    if username.is_empty() || username.contains('\0') {
        return Err(Error::new(E_INVALIDARG, "a marshaled certificate username is required"));
    }
    let username = username.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let mut credential_type = CRED_MARSHAL_TYPE::default();
    let mut credential = ptr::null_mut();
    unsafe { CredUnmarshalCredentialW(PCWSTR(username.as_ptr()), &mut credential_type, &mut credential) }
        .map_err(|_| Error::new(E_INVALIDARG, "username must be a marshaled certificate credential"))?;
    let credential = CredentialBuffer(credential);
    if credential_type != CertCredential || credential.0.is_null() {
        return Err(Error::new(E_INVALIDARG, "username must identify a certificate"));
    }
    // SAFETY: CredUnmarshalCredentialW returned a CertCredential allocation.
    let certificate_info = unsafe { &*credential.0.cast::<CERT_CREDENTIAL_INFO>() };
    if usize::try_from(certificate_info.cbSize).ok() != Some(size_of::<CERT_CREDENTIAL_INFO>()) {
        return Err(Error::new(E_INVALIDARG, "invalid certificate credential"));
    }
    let mut hash = certificate_info.rgbHashOfCert;
    let hash_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(hash.len()).expect("certificate hashes fit in u32"),
        pbData: hash.as_mut_ptr(),
    };
    let store = unsafe { CertOpenSystemStoreW(None, w!("MY")) }?;
    let certificate = unsafe {
        CertFindCertificateInStore(
            store,
            X509_ASN_ENCODING,
            0,
            CERT_FIND_HASH,
            Some(ptr::from_ref(&hash_blob).cast()),
            None,
        )
    };
    let lookup_error = certificate.is_null().then(Error::from_thread);
    // A returned certificate context retains its own reference to the store.
    let _ = unsafe { CertCloseStore(Some(store), 0) };
    if let Some(error) = lookup_error {
        return Err(Error::new(
            error.code(),
            "selected smart-card certificate is not available",
        ));
    }
    let certificate = CertificateContext(certificate);
    identity_from_certificate(unsafe { &*certificate.0 })
}

fn identity_from_certificate(certificate: &CERT_CONTEXT) -> Result<SmartCardIdentity> {
    let mut length = 0;
    unsafe { CertGetCertificateContextProperty(certificate, CERT_KEY_PROV_INFO_PROP_ID, None, &mut length) }?;
    let length = usize::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
    if length < size_of::<CRYPT_KEY_PROV_INFO>() {
        return Err(Error::new(
            E_INVALIDARG,
            "certificate key provider information is incomplete",
        ));
    }
    // The Windows property contains a struct followed by strings and requires pointer alignment.
    let mut provider_info = vec![0usize; length.div_ceil(size_of::<usize>())];
    let mut length = u32::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
    unsafe {
        CertGetCertificateContextProperty(
            certificate,
            CERT_KEY_PROV_INFO_PROP_ID,
            Some(provider_info.as_mut_ptr().cast()),
            &mut length,
        )
    }?;
    // SAFETY: Windows filled the aligned allocation with CRYPT_KEY_PROV_INFO and its referenced strings.
    let provider_info = unsafe { &*provider_info.as_ptr().cast::<CRYPT_KEY_PROV_INFO>() };
    if provider_info.pwszContainerName.is_null() || provider_info.pwszProvName.is_null() {
        return Err(Error::new(
            E_INVALIDARG,
            "certificate key provider information is incomplete",
        ));
    }
    let container_name = unsafe { provider_info.pwszContainerName.to_string() }?;
    let csp_name = unsafe { provider_info.pwszProvName.to_string() }?;
    if container_name.is_empty() || csp_name != "Microsoft Smart Card Key Storage Provider" {
        return Err(Error::new(
            E_INVALIDARG,
            "smart-card logon requires a Microsoft smart-card CNG key",
        ));
    }
    // SAFETY: A certificate context owns `cbCertEncoded` bytes at `pbCertEncoded`.
    let encoded = unsafe {
        std::slice::from_raw_parts(
            certificate.pbCertEncoded,
            usize::try_from(certificate.cbCertEncoded).map_err(|_| Error::from_hresult(E_INVALIDARG))?,
        )
    };
    let reader_name = reader_holding(&container_name, encoded)?;
    Ok(SmartCardIdentity {
        certificate: encoded.to_vec(),
        reader_name,
        container_name,
        csp_name,
        key: SmartCardKey::Device(SmartCardType::WindowsNative),
    })
}

/// Finds the reader whose card holds `container_name` with `certificate` stored beside its key.
///
/// The smart-card key storage provider exposes the reader name only as a set-only property, so the
/// readers are probed through fully qualified `\\.\<reader>\<container>` key names instead.
// UNTESTED: The selected certificate must resolve to the reader holding its card and container.
// PKINIT and delegated logon both depend on this association, and the key must never be exported.
// Verify both logons with a physical card, and with a second reader attached, when changing this resolution.
fn reader_holding(container_name: &str, certificate: &[u8]) -> Result<String> {
    let mut context = 0;
    scard_result(unsafe { SCardEstablishContext(SCARD_SCOPE_USER, None, None, &mut context) })?;
    let context = ScardContext(context);
    let mut length = 0;
    let status = unsafe { SCardListReadersW(context.0, PCWSTR::null(), None, &mut length) };
    if status == SCARD_E_NO_READERS_AVAILABLE.0 {
        return Err(reader_unavailable());
    }
    scard_result(status)?;
    let mut readers = vec![0u16; usize::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?];
    scard_result(unsafe {
        SCardListReadersW(
            context.0,
            PCWSTR::null(),
            Some(PWSTR(readers.as_mut_ptr())),
            &mut length,
        )
    })?;
    readers.truncate(usize::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?);

    let mut provider = NCRYPT_PROV_HANDLE::default();
    unsafe { NCryptOpenStorageProvider(&mut provider, MS_SMART_CARD_KEY_STORAGE_PROVIDER, 0) }?;
    let provider = NcryptObject(provider.into());
    for reader in readers.split(|unit| *unit == 0).filter(|reader| !reader.is_empty()) {
        let reader =
            String::from_utf16(reader).map_err(|_| Error::new(E_INVALIDARG, "invalid smart-card reader name"))?;
        let key_name = format!(r"\\.\{reader}\{container_name}")
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let mut key = NCRYPT_KEY_HANDLE::default();
        // A reader without this container, or without a card, is not the one holding the key.
        if unsafe {
            NCryptOpenKey(
                NCRYPT_PROV_HANDLE(provider.0.0),
                &mut key,
                PCWSTR(key_name.as_ptr()),
                CERT_KEY_SPEC(0),
                NCRYPT_SILENT_FLAG,
            )
        }
        .is_err()
        {
            continue;
        }
        let key = NcryptObject(key.into());
        if key_certificate(key.0).as_deref() == Some(certificate) {
            return Ok(reader);
        }
    }
    Err(reader_unavailable())
}

fn key_certificate(key: NCRYPT_HANDLE) -> Option<Vec<u8>> {
    let mut length = 0;
    unsafe { NCryptGetProperty(key, NCRYPT_CERTIFICATE_PROPERTY, None, &mut length, Default::default()) }.ok()?;
    let mut certificate = vec![0u8; usize::try_from(length).ok()?];
    unsafe {
        NCryptGetProperty(
            key,
            NCRYPT_CERTIFICATE_PROPERTY,
            Some(&mut certificate),
            &mut length,
            Default::default(),
        )
    }
    .ok()?;
    certificate.truncate(usize::try_from(length).ok()?);
    Some(certificate)
}

fn reader_unavailable() -> Error {
    Error::new(E_INVALIDARG, "smart-card reader is unavailable")
}

fn scard_result(status: i32) -> Result<()> {
    HRESULT(status).ok()
}

struct ScardContext(usize);

impl Drop for ScardContext {
    fn drop(&mut self) {
        let _ = unsafe { SCardReleaseContext(self.0) };
    }
}

struct CredentialBuffer(*mut c_void);

impl Drop for CredentialBuffer {
    fn drop(&mut self) {
        unsafe { CredFree(self.0) };
    }
}

struct NcryptObject(NCRYPT_HANDLE);

impl Drop for NcryptObject {
    fn drop(&mut self) {
        let _ = unsafe { NCryptFreeObject(self.0) };
    }
}
struct CertificateContext(*const CERT_CONTEXT);

impl Drop for CertificateContext {
    fn drop(&mut self) {
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}
