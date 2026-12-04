use std::ffi::c_void;
use std::ptr;

use ironrdp_connector::SmartCardIdentity;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Security::Credentials::{
    CERT_CREDENTIAL_INFO, CRED_MARSHAL_TYPE, CertCredential, CredFree, CredUnmarshalCredentialW,
};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_HASH, CERT_KEY_PROV_INFO_PROP_ID, CRYPT_ACQUIRE_COMPARE_KEY_FLAG,
    CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG, CRYPT_ACQUIRE_SILENT_FLAG, CRYPT_INTEGER_BLOB, CRYPT_KEY_PROV_INFO,
    CertCloseStore, CertFindCertificateInStore, CertFreeCertificateContext, CertGetCertificateContextProperty,
    CertOpenSystemStoreW, CryptAcquireCertificatePrivateKey, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE, NCRYPT_HANDLE,
    NCRYPT_READER_PROPERTY, NCryptFreeObject, NCryptGetProperty, X509_ASN_ENCODING,
};
use windows::core::{BOOL, Error, PCWSTR, Result, w};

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
    let mut handle = HCRYPTPROV_OR_NCRYPT_KEY_HANDLE::default();
    let mut caller_free = BOOL::default();
    unsafe {
        CryptAcquireCertificatePrivateKey(
            certificate,
            CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG | CRYPT_ACQUIRE_COMPARE_KEY_FLAG | CRYPT_ACQUIRE_SILENT_FLAG,
            None,
            &mut handle,
            None,
            Some(&mut caller_free),
        )
    }?;
    let key = NativeKey {
        handle: NCRYPT_HANDLE(handle.0),
        caller_free: caller_free.as_bool(),
    };
    let mut length = 0;
    unsafe {
        NCryptGetProperty(
            key.handle,
            NCRYPT_READER_PROPERTY,
            None,
            &mut length,
            Default::default(),
        )
    }?;
    let mut reader = vec![0u8; usize::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?];
    unsafe {
        NCryptGetProperty(
            key.handle,
            NCRYPT_READER_PROPERTY,
            Some(&mut reader),
            &mut length,
            Default::default(),
        )
    }?;
    let length = usize::try_from(length).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
    let reader = reader
        .get(..length)
        .filter(|reader| reader.len().is_multiple_of(2) && reader.ends_with(&[0, 0]))
        .ok_or_else(|| Error::new(E_INVALIDARG, "invalid smart-card reader name"))?;
    let reader = reader
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|character| *character != 0)
        .collect::<Vec<_>>();
    let reader_name =
        String::from_utf16(&reader).map_err(|_| Error::new(E_INVALIDARG, "invalid smart-card reader name"))?;
    if reader_name.is_empty() {
        return Err(Error::new(E_INVALIDARG, "smart-card reader is unavailable"));
    }
    // UNTESTED: The Windows store/provider must resolve the selected certificate to the card's reader/container.
    // This association must support PKINIT and delegated logon without exporting the key.
    // Verify both logons with a physical card when changing this resolution.
    Ok(SmartCardIdentity {
        certificate: unsafe {
            std::slice::from_raw_parts(
                certificate.pbCertEncoded,
                usize::try_from(certificate.cbCertEncoded).map_err(|_| Error::from_hresult(E_INVALIDARG))?,
            )
        }
        .to_vec(),
        reader_name,
        container_name,
        csp_name,
        private_key: None,
    })
}

struct CredentialBuffer(*mut c_void);

impl Drop for CredentialBuffer {
    fn drop(&mut self) {
        unsafe { CredFree(self.0) };
    }
}

struct NativeKey {
    handle: NCRYPT_HANDLE,
    caller_free: bool,
}

impl Drop for NativeKey {
    fn drop(&mut self) {
        if self.caller_free {
            let _ = unsafe { NCryptFreeObject(self.handle) };
        }
    }
}

struct CertificateContext(*const CERT_CONTEXT);

impl Drop for CertificateContext {
    fn drop(&mut self) {
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}
