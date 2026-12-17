//! MS-RDPEWA PDUs: CBOR request maps and HRESULT-prefixed responses.

mod cbor;

pub use cbor::{CborKey, CborValue, decode_all, decode_value, encode_to_vec, encode_value, encoded_size};

use ironrdp_core::{
    DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err, other_err,
};
use ironrdp_dvc::DvcEncode;
use std::collections::BTreeMap;

/// HRESULT success.
pub const S_OK: u32 = 0;
/// HRESULT `E_NOTIMPL`.
pub const E_NOTIMPL: u32 = 0x8000_4001;
/// HRESULT `E_FAIL`.
pub const E_FAIL: u32 = 0x8000_4005;
/// HRESULT `E_INVALIDARG`.
pub const E_INVALIDARG: u32 = 0x8007_0057;
/// HRESULT `E_ABORT` (operation cancelled).
pub const E_ABORT: u32 = 0x8000_4004;
/// HRESULT `HRESULT_FROM_WIN32(ERROR_BUSY)` — ceremony already in progress.
pub const E_BUSY: u32 = 0x8007_00AA;

/// `[MS-RDPEWA]` section 2.2.1 `flags` bit requiring user verification.
pub const CTAPCLT_UV_REQUIRED_FLAG: u32 = 0x0040_0000;
/// `[MS-RDPEWA]` section 2.2.1 `flags` bit preferring user verification.
pub const CTAPCLT_UV_PREFERRED_FLAG: u32 = 0x0080_0000;
/// `[MS-RDPEWA]` section 2.2.1 `flags` bit discouraging user verification.
pub const CTAPCLT_UV_NOT_REQUIRED_FLAG: u32 = 0x0100_0000;

/// MS-RDPEWA RPC command identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum RpcCommand {
    WebAuthn = 5,
    Iuvpaa = 6,
    CancelCurOp = 7,
    ApiVersion = 8,
    GetCredentials = 9,
    GetAuthenticatorList = 12,
}

impl RpcCommand {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            5 => Some(Self::WebAuthn),
            6 => Some(Self::Iuvpaa),
            7 => Some(Self::CancelCurOp),
            8 => Some(Self::ApiVersion),
            9 => Some(Self::GetCredentials),
            12 => Some(Self::GetAuthenticatorList),
            _ => None,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::WebAuthn => 5,
            Self::Iuvpaa => 6,
            Self::CancelCurOp => 7,
            Self::ApiVersion => 8,
            Self::GetCredentials => 9,
            Self::GetAuthenticatorList => 12,
        }
    }
}

/// WEB_AUTHN subcommand byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WebAuthnSubcommand {
    MakeCredential = 0x01,
    GetAssertion = 0x02,
}

impl WebAuthnSubcommand {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::MakeCredential),
            0x02 => Some(Self::GetAssertion),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::MakeCredential => 0x01,
            Self::GetAssertion => 0x02,
        }
    }
}

/// Authenticator attachment preference from `webAuthNPara`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum Attachment {
    #[default]
    Any = 0,
    Platform = 1,
    CrossPlatform = 2,
}

impl Attachment {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Platform,
            2 => Self::CrossPlatform,
            _ => Self::Any,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Any => 0,
            Self::Platform => 1,
            Self::CrossPlatform => 2,
        }
    }
}

/// User verification requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum UserVerification {
    #[default]
    Any = 0,
    Required = 1,
    Preferred = 2,
    Discouraged = 3,
}

impl UserVerification {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Required,
            2 => Self::Preferred,
            3 => Self::Discouraged,
            _ => Self::Any,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Any => 0,
            Self::Required => 1,
            Self::Preferred => 2,
            Self::Discouraged => 3,
        }
    }
}

/// Attestation conveyance preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum Attestation {
    #[default]
    Any = 0,
    None = 1,
    Indirect = 2,
    Direct = 3,
}

impl Attestation {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::None,
            2 => Self::Indirect,
            3 => Self::Direct,
            _ => Self::Any,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Any => 0,
            Self::None => 1,
            Self::Indirect => 2,
            Self::Direct => 3,
        }
    }
}

/// Optional WebAuthn parameters carried beside the CTAP request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WebAuthnPara {
    pub attachment: Attachment,
    pub require_resident_key: bool,
    pub prefer_resident_key: bool,
    pub user_verification: UserVerification,
    pub attestation: Attestation,
    pub cancellation_id: Option<Vec<u8>>,
    pub ui_origin: Option<String>,
    /// Remaining unknown/optional CBOR map entries.
    pub extra: BTreeMap<CborKey, CborValue>,
}

impl WebAuthnPara {
    pub fn decode(value: &CborValue) -> DecodeResult<Self> {
        let map = value.as_map()?;
        let mut para = Self::default();
        for (key, val) in map {
            match key {
                CborKey::Text(name) => match name.as_str() {
                    "attachment" => para.attachment = Attachment::from_u32(val.as_u32()?),
                    "requireResident" | "requireResidentKey" => para.require_resident_key = val.as_bool()?,
                    "preferResident" => para.prefer_resident_key = val.as_bool()?,
                    "userVerification" => para.user_verification = UserVerification::from_u32(val.as_u32()?),
                    "attestationPreference" | "attestation" => para.attestation = Attestation::from_u32(val.as_u32()?),
                    "cancellationId" => para.cancellation_id = Some(val.as_bytes()?.to_vec()),
                    "uiOrigin" => para.ui_origin = Some(val.as_text()?.to_owned()),
                    _ => {
                        para.extra.insert(key.clone(), val.clone());
                    }
                },
                other => {
                    para.extra.insert(other.clone(), val.clone());
                }
            }
        }
        Ok(para)
    }

    pub fn encode(&self) -> CborValue {
        let mut map = BTreeMap::new();
        map.insert(
            CborKey::text("attachment"),
            CborValue::Unsigned(u64::from(self.attachment.as_u32())),
        );
        map.insert(
            CborKey::text("requireResident"),
            CborValue::Bool(self.require_resident_key),
        );
        map.insert(
            CborKey::text("preferResident"),
            CborValue::Bool(self.prefer_resident_key),
        );
        map.insert(
            CborKey::text("userVerification"),
            CborValue::Unsigned(u64::from(self.user_verification.as_u32())),
        );
        map.insert(
            CborKey::text("attestationPreference"),
            CborValue::Unsigned(u64::from(self.attestation.as_u32())),
        );
        if let Some(id) = &self.cancellation_id {
            map.insert(CborKey::text("cancellationId"), CborValue::Bytes(id.clone()));
        }
        if let Some(origin) = &self.ui_origin {
            map.insert(CborKey::text("uiOrigin"), CborValue::Text(origin.clone()));
        }
        for (k, v) in &self.extra {
            map.insert(k.clone(), v.clone());
        }
        CborValue::Map(map)
    }
}

/// WEB_AUTHN request body: subcommand + CTAP CBOR payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAuthnRequestBody {
    pub subcommand: WebAuthnSubcommand,
    /// Raw CTAP CBOR map bytes (without the leading subcommand byte).
    pub ctap_cbor: Vec<u8>,
}

impl WebAuthnRequestBody {
    pub fn decode(bytes: &[u8]) -> DecodeResult<Self> {
        if bytes.is_empty() {
            return Err(invalid_field_err!("request", "body", "empty WEB_AUTHN request"));
        }
        let subcommand = WebAuthnSubcommand::from_u8(bytes[0])
            .ok_or_else(|| invalid_field_err!("request", "subcommand", "unknown WEB_AUTHN subcommand"))?;
        Ok(Self {
            subcommand,
            ctap_cbor: bytes[1..].to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.ctap_cbor.len());
        out.push(self.subcommand.as_u8());
        out.extend_from_slice(&self.ctap_cbor);
        out
    }
}

/// Decoded MS-RDPEWA request.
#[derive(Debug, Clone, PartialEq)]
pub struct RdpewaRequest {
    pub command: RpcCommand,
    pub flags: u32,
    pub rp_id: Option<String>,
    pub timeout_ms: u32,
    pub transaction_id: Vec<u8>,
    pub client_data_json: Option<Vec<u8>>,
    pub webauthn_para: Option<WebAuthnPara>,
    /// For WEB_AUTHN: subcommand + CTAP body. For other commands often empty.
    pub request_body: Vec<u8>,
    /// Full original map for forward-compat.
    pub raw: BTreeMap<CborKey, CborValue>,
}

impl RdpewaRequest {
    pub fn decode(data: &[u8]) -> DecodeResult<Self> {
        let value = decode_all(data)?;
        let map = value.into_map()?;
        let command_u32 = map
            .get(&CborKey::text("command"))
            .ok_or_else(|| invalid_field_err!("request", "command", "missing"))?
            .as_u32()?;
        let command = RpcCommand::from_u32(command_u32)
            .ok_or_else(|| invalid_field_err!("request", "command", "unsupported RPC command"))?;

        let flags = map
            .get(&CborKey::text("flags"))
            .map(CborValue::as_u32)
            .transpose()?
            .unwrap_or(0);
        let rp_id = map
            .get(&CborKey::text("rpId"))
            .map(CborValue::as_text)
            .transpose()?
            .map(str::to_owned);
        let timeout_ms = map
            .get(&CborKey::text("timeout"))
            .map(CborValue::as_u32)
            .transpose()?
            .unwrap_or(0);
        let transaction_id = map
            .get(&CborKey::text("transactionId"))
            .map(CborValue::as_bytes)
            .transpose()?
            .map(|b| b.to_vec())
            .unwrap_or_default();
        let client_data_json = map
            .get(&CborKey::text("clientDataJSON"))
            .map(CborValue::as_bytes)
            .transpose()?
            .map(|b| b.to_vec());
        let webauthn_para = map
            .get(&CborKey::text("webAuthNPara"))
            .map(WebAuthnPara::decode)
            .transpose()?;
        let request_body = map
            .get(&CborKey::text("request"))
            .map(CborValue::as_bytes)
            .transpose()?
            .map(|b| b.to_vec())
            .unwrap_or_default();

        Ok(Self {
            command,
            flags,
            rp_id,
            timeout_ms,
            transaction_id,
            client_data_json,
            webauthn_para,
            request_body,
            raw: map,
        })
    }

    pub fn encode(&self) -> EncodeResult<Vec<u8>> {
        let mut map = BTreeMap::new();
        map.insert(
            CborKey::text("command"),
            CborValue::Unsigned(u64::from(self.command.as_u32())),
        );
        map.insert(CborKey::text("flags"), CborValue::Unsigned(u64::from(self.flags)));
        if let Some(rp_id) = &self.rp_id {
            map.insert(CborKey::text("rpId"), CborValue::Text(rp_id.clone()));
        }
        map.insert(
            CborKey::text("timeout"),
            CborValue::Unsigned(u64::from(self.timeout_ms)),
        );
        if !self.transaction_id.is_empty() {
            map.insert(
                CborKey::text("transactionId"),
                CborValue::Bytes(self.transaction_id.clone()),
            );
        }
        if !self.request_body.is_empty() {
            map.insert(CborKey::text("request"), CborValue::Bytes(self.request_body.clone()));
        }
        if let Some(cdj) = &self.client_data_json {
            map.insert(CborKey::text("clientDataJSON"), CborValue::Bytes(cdj.clone()));
        }
        if let Some(para) = &self.webauthn_para {
            map.insert(CborKey::text("webAuthNPara"), para.encode());
        }
        encode_to_vec(&CborValue::Map(map))
    }

    pub fn webauthn_body(&self) -> DecodeResult<WebAuthnRequestBody> {
        WebAuthnRequestBody::decode(&self.request_body)
    }
}

/// MS-RDPEWA response: little-endian HRESULT + optional payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdpewaResponse {
    pub hresult: u32,
    pub payload: Vec<u8>,
}

impl RdpewaResponse {
    pub fn ok_empty() -> Self {
        Self {
            hresult: S_OK,
            payload: Vec::new(),
        }
    }

    pub fn from_hresult(hresult: u32) -> Self {
        Self {
            hresult,
            payload: Vec::new(),
        }
    }

    pub fn with_u32(hresult: u32, value: u32) -> Self {
        Self {
            hresult,
            payload: value.to_le_bytes().to_vec(),
        }
    }

    pub fn with_payload(hresult: u32, payload: Vec<u8>) -> Self {
        Self { hresult, payload }
    }

    pub fn decode(data: &[u8]) -> DecodeResult<Self> {
        if data.len() < 4 {
            return Err(invalid_field_err!("response", "hresult", "not enough bytes"));
        }
        let mut cursor = ReadCursor::new(data);
        let hresult = cursor.read_u32();
        Ok(Self {
            hresult,
            payload: cursor.read_remaining().to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.wire_len());
        out.extend_from_slice(&self.hresult.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn encode_into(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if dst.len() < self.wire_len() {
            return Err(other_err!("response", "not enough space"));
        }
        dst.write_u32(self.hresult);
        dst.write_slice(&self.payload);
        Ok(())
    }

    pub fn wire_len(&self) -> usize {
        4 + self.payload.len()
    }

    pub fn payload_u32(&self) -> DecodeResult<u32> {
        let bytes: [u8; 4] = self
            .payload
            .get(..4)
            .and_then(|slice| slice.try_into().ok())
            .ok_or_else(|| invalid_field_err!("response", "payload", "expected u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }
}

/// Authenticator device metadata in a WEB_AUTHN response (`deviceInfo` map).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub max_msg_size: u32,
    pub max_serialized_large_blob_array: u32,
    pub provider_type: String,
    pub provider_name: String,
    pub device_path: String,
    pub manufacturer: String,
    pub product: String,
    pub aa_guid: [u8; 16],
    pub uv_status: u32,
    pub uv_retries: u32,
    pub transports: u32,
    pub resident_key: Option<bool>,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self {
            max_msg_size: 1200,
            max_serialized_large_blob_array: 1024,
            provider_type: String::from("Platform"),
            provider_name: String::from("IronRDPWebAuthnProvider"),
            device_path: String::new(),
            manufacturer: String::new(),
            product: String::new(),
            aa_guid: [0; 16],
            uv_status: 0,
            uv_retries: 0,
            transports: 0,
            resident_key: None,
        }
    }
}

impl DeviceInfo {
    pub fn encode(&self) -> CborValue {
        let mut map = BTreeMap::new();
        map.insert(
            CborKey::text("maxMsgSize"),
            CborValue::Unsigned(u64::from(self.max_msg_size)),
        );
        map.insert(
            CborKey::text("maxSerializedLargeBlobArray"),
            CborValue::Unsigned(u64::from(self.max_serialized_large_blob_array)),
        );
        map.insert(
            CborKey::text("providerType"),
            CborValue::Text(self.provider_type.clone()),
        );
        map.insert(
            CborKey::text("providerName"),
            CborValue::Text(self.provider_name.clone()),
        );
        map.insert(CborKey::text("devicePath"), CborValue::Text(self.device_path.clone()));
        map.insert(
            CborKey::text("Manufacturer"),
            CborValue::Text(self.manufacturer.clone()),
        );
        map.insert(CborKey::text("Product"), CborValue::Text(self.product.clone()));
        map.insert(CborKey::text("aaGuid"), CborValue::Bytes(self.aa_guid.to_vec()));
        map.insert(
            CborKey::text("uvStatus"),
            CborValue::Unsigned(u64::from(self.uv_status)),
        );
        map.insert(
            CborKey::text("uvRetries"),
            CborValue::Unsigned(u64::from(self.uv_retries)),
        );
        map.insert(
            CborKey::text("transports"),
            CborValue::Unsigned(u64::from(self.transports)),
        );
        if let Some(rk) = self.resident_key {
            map.insert(CborKey::text("residentKey"), CborValue::Bool(rk));
        }
        CborValue::Map(map)
    }

    pub fn decode(value: &CborValue) -> DecodeResult<Self> {
        let map = value.as_map()?;
        let mut info = Self::default();
        if let Some(v) = map.get(&CborKey::text("maxMsgSize")) {
            info.max_msg_size = v.as_u32()?;
        }
        if let Some(v) = map.get(&CborKey::text("maxSerializedLargeBlobArray")) {
            info.max_serialized_large_blob_array = v.as_u32()?;
        }
        if let Some(v) = map.get(&CborKey::text("providerType")) {
            info.provider_type = v.as_text()?.to_owned();
        }
        if let Some(v) = map.get(&CborKey::text("providerName")) {
            info.provider_name = v.as_text()?.to_owned();
        }
        if let Some(v) = map.get(&CborKey::text("devicePath")) {
            info.device_path = v.as_text()?.to_owned();
        }
        if let Some(v) = map
            .get(&CborKey::text("Manufacturer"))
            .or_else(|| map.get(&CborKey::text("manufacturer")))
        {
            info.manufacturer = v.as_text()?.to_owned();
        }
        if let Some(v) = map
            .get(&CborKey::text("Product"))
            .or_else(|| map.get(&CborKey::text("product")))
        {
            info.product = v.as_text()?.to_owned();
        }
        if let Some(v) = map.get(&CborKey::text("aaGuid")) {
            let b = v.as_bytes()?;
            if b.len() == 16 {
                info.aa_guid.copy_from_slice(b);
            }
        }
        if let Some(v) = map.get(&CborKey::text("uvStatus")) {
            info.uv_status = v.as_u32()?;
        }
        if let Some(v) = map.get(&CborKey::text("uvRetries")) {
            info.uv_retries = v.as_u32()?;
        }
        if let Some(v) = map.get(&CborKey::text("transports")) {
            info.transports = v.as_u32()?;
        }
        if let Some(v) = map.get(&CborKey::text("residentKey")) {
            info.resident_key = Some(v.as_bool()?);
        }
        Ok(info)
    }
}

/// WEB_AUTHN success payload CBOR map fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAuthnResponsePayload {
    pub device_info: DeviceInfo,
    pub status: u32,
    /// CTAP status byte + CTAP CBOR response body.
    pub response: Vec<u8>,
}

impl WebAuthnResponsePayload {
    pub fn encode(&self) -> EncodeResult<Vec<u8>> {
        let mut map = BTreeMap::new();
        map.insert(CborKey::text("deviceInfo"), self.device_info.encode());
        map.insert(CborKey::text("status"), CborValue::Unsigned(u64::from(self.status)));
        map.insert(CborKey::text("response"), CborValue::Bytes(self.response.clone()));
        encode_to_vec(&CborValue::Map(map))
    }

    pub fn decode(data: &[u8]) -> DecodeResult<Self> {
        let value = decode_all(data)?;
        let map = value.as_map()?;
        let device_info = map
            .get(&CborKey::text("deviceInfo"))
            .map(DeviceInfo::decode)
            .transpose()?
            .unwrap_or_default();
        let status = map
            .get(&CborKey::text("status"))
            .or_else(|| map.get(&CborKey::text("Status")))
            .map(CborValue::as_u32)
            .transpose()?
            .unwrap_or(0);
        let response = map
            .get(&CborKey::text("response"))
            .or_else(|| map.get(&CborKey::text("Response")))
            .map(CborValue::as_bytes)
            .transpose()?
            .map(|b| b.to_vec())
            .unwrap_or_default();
        Ok(Self {
            device_info,
            status,
            response,
        })
    }
}

/// One credential in a `CTAPCBOR_RPC_COMMAND_GET_CREDENTIALS` response.
///
/// Per [MS-RDPEWA 2.2.2.2], the response is a CBOR array of maps with unsigned integer keys.
/// The authenticator logo (key 7) is not kept.
///
/// Decoding requires the credential ID and the relying party and user IDs, which identify the credential. The
/// specification gives no presence rules, so an absent version, flag or transport set decodes as 0 or `false`,
/// the values an authenticator reports when it has nothing to say. Keys this type does not know are ignored, so a
/// newer version's additions do not fail the list.
///
/// Encoding writes every key but the optional names, as a client reporting its own credentials knows each value; a
/// decoded credential re-encoded therefore states the defaults its source left out.
///
/// [MS-RDPEWA 2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/13771d3f-2ee3-4292-bbfe-853021efb6c0
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMetadata {
    /// Key 0: version of this metadata.
    pub version: u32,
    /// Key 1: credential ID.
    pub credential_id: Vec<u8>,
    /// Key 2 `id`: relying party ID.
    pub rp_id: String,
    /// Key 2 `name`: relying party name.
    pub rp_name: Option<String>,
    /// Key 3 `id`: user handle.
    pub user_id: Vec<u8>,
    /// Key 3 `name`: user name.
    pub user_name: Option<String>,
    /// Key 3 `displayName`: user display name.
    pub user_display_name: Option<String>,
    /// Key 4: whether the credential can be removed from the authenticator.
    pub removable: bool,
    /// Key 5: whether the credential is backed up.
    pub backed_up: bool,
    /// Key 6: name of the authenticator holding the credential, such as "Windows Hello".
    pub authenticator_name: Option<String>,
    /// Key 8: whether the credential applies to third-party payment.
    pub third_party_payment: bool,
    /// Key 9: transports the credential supports.
    pub transports: u32,
}

impl CredentialMetadata {
    fn encode(&self) -> CborValue {
        let mut rp = BTreeMap::new();
        rp.insert(CborKey::text("id"), CborValue::Text(self.rp_id.clone()));
        if let Some(name) = &self.rp_name {
            rp.insert(CborKey::text("name"), CborValue::Text(name.clone()));
        }
        let mut user = BTreeMap::new();
        user.insert(CborKey::text("id"), CborValue::Bytes(self.user_id.clone()));
        if let Some(name) = &self.user_name {
            user.insert(CborKey::text("name"), CborValue::Text(name.clone()));
        }
        if let Some(display_name) = &self.user_display_name {
            user.insert(CborKey::text("displayName"), CborValue::Text(display_name.clone()));
        }

        let mut map = BTreeMap::new();
        map.insert(CborKey::Int(0), CborValue::Unsigned(u64::from(self.version)));
        map.insert(CborKey::Int(1), CborValue::Bytes(self.credential_id.clone()));
        map.insert(CborKey::Int(2), CborValue::Map(rp));
        map.insert(CborKey::Int(3), CborValue::Map(user));
        map.insert(CborKey::Int(4), CborValue::Bool(self.removable));
        map.insert(CborKey::Int(5), CborValue::Bool(self.backed_up));
        if let Some(name) = &self.authenticator_name {
            map.insert(CborKey::Int(6), CborValue::Text(name.clone()));
        }
        map.insert(CborKey::Int(8), CborValue::Bool(self.third_party_payment));
        map.insert(CborKey::Int(9), CborValue::Unsigned(u64::from(self.transports)));
        CborValue::Map(map)
    }

    fn decode(value: &CborValue) -> DecodeResult<Self> {
        let map = value.as_map()?;
        let text = |value: &CborValue| value.as_text().map(str::to_owned);

        let credential_id = map
            .get(&CborKey::Int(1))
            .ok_or_else(|| invalid_field_err!("credential", "credentialId", "missing"))?
            .as_bytes()?
            .to_vec();
        let rp = map
            .get(&CborKey::Int(2))
            .ok_or_else(|| invalid_field_err!("credential", "rp", "missing"))?
            .as_map()?;
        let user = map
            .get(&CborKey::Int(3))
            .ok_or_else(|| invalid_field_err!("credential", "user", "missing"))?
            .as_map()?;

        let rp_id = field(rp, CborKey::text("id"), text)?
            .ok_or_else(|| invalid_field_err!("credential", "rp.id", "missing"))?;
        let user_id = user
            .get(&CborKey::text("id"))
            .ok_or_else(|| invalid_field_err!("credential", "user.id", "missing"))?
            .as_bytes()?
            .to_vec();

        Ok(Self {
            version: field(map, CborKey::Int(0), CborValue::as_u32)?.unwrap_or(0),
            credential_id,
            rp_id,
            rp_name: field(rp, CborKey::text("name"), text)?,
            user_id,
            user_name: field(user, CborKey::text("name"), text)?,
            user_display_name: field(user, CborKey::text("displayName"), text)?,
            removable: field(map, CborKey::Int(4), CborValue::as_bool)?.unwrap_or(false),
            backed_up: field(map, CborKey::Int(5), CborValue::as_bool)?.unwrap_or(false),
            authenticator_name: field(map, CborKey::Int(6), text)?,
            third_party_payment: field(map, CborKey::Int(8), CborValue::as_bool)?.unwrap_or(false),
            transports: field(map, CborKey::Int(9), CborValue::as_u32)?.unwrap_or(0),
        })
    }

    /// Encodes a `CTAPCBOR_RPC_COMMAND_GET_CREDENTIALS` response payload (the bytes after the HRESULT).
    pub fn encode_list(credentials: &[Self]) -> EncodeResult<Vec<u8>> {
        encode_to_vec(&CborValue::Array(credentials.iter().map(Self::encode).collect()))
    }

    /// Decodes a `CTAPCBOR_RPC_COMMAND_GET_CREDENTIALS` response payload (the bytes after the HRESULT).
    pub fn decode_list(data: &[u8]) -> DecodeResult<Vec<Self>> {
        decode_all(data)?.as_array()?.iter().map(Self::decode).collect()
    }
}

/// Reads `key` from `entity` with `read`: `None` when the key is absent, an error when its value has the wrong type.
fn field<'a, T>(
    entity: &'a BTreeMap<CborKey, CborValue>,
    key: CborKey,
    read: impl FnOnce(&'a CborValue) -> DecodeResult<T>,
) -> DecodeResult<Option<T>> {
    entity.get(&key).map(read).transpose()
}

/// Build a CTAP-style response body: status byte + CBOR map.
pub fn encode_ctap_response(status: u8, body: &CborValue) -> EncodeResult<Vec<u8>> {
    let body_bytes = encode_to_vec(body)?;
    let mut out = Vec::with_capacity(1 + body_bytes.len());
    out.push(status);
    out.extend_from_slice(&body_bytes);
    Ok(out)
}

impl Encode for RdpewaResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.wire_len());
        self.encode_into(dst)
    }

    fn name(&self) -> &'static str {
        "RDPEWA_RESPONSE"
    }

    fn size(&self) -> usize {
        self.wire_len()
    }
}

impl DvcEncode for RdpewaResponse {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tx() -> Vec<u8> {
        (0u8..16).collect()
    }

    #[test]
    fn api_version_request_roundtrip() {
        let req = RdpewaRequest {
            command: RpcCommand::ApiVersion,
            flags: 0,
            rp_id: None,
            timeout_ms: 0,
            transaction_id: sample_tx(),
            client_data_json: None,
            webauthn_para: None,
            request_body: Vec::new(),
            raw: BTreeMap::new(),
        };
        let encoded = req.encode().unwrap();
        let decoded = RdpewaRequest::decode(&encoded).unwrap();
        assert_eq!(decoded.command, RpcCommand::ApiVersion);
        assert_eq!(decoded.transaction_id, sample_tx());
    }

    #[test]
    fn response_u32_payload() {
        let resp = RdpewaResponse::with_u32(S_OK, 4);
        let bytes = resp.to_bytes();
        assert_eq!(bytes.len(), 8);
        let decoded = RdpewaResponse::decode(&bytes).unwrap();
        assert_eq!(decoded.hresult, S_OK);
        assert_eq!(decoded.payload_u32().unwrap(), 4);
    }

    #[test]
    fn cancel_response_hresult_only() {
        let resp = RdpewaResponse::from_hresult(S_OK);
        let bytes = resp.to_bytes();
        assert_eq!(bytes, [0, 0, 0, 0]);
    }

    #[test]
    fn webauthn_body_parse() {
        let body = WebAuthnRequestBody {
            subcommand: WebAuthnSubcommand::MakeCredential,
            ctap_cbor: vec![0xa1, 0x01, 0x60],
        };
        let encoded = body.encode();
        let decoded = WebAuthnRequestBody::decode(&encoded).unwrap();
        assert_eq!(decoded.subcommand, WebAuthnSubcommand::MakeCredential);
        assert_eq!(decoded.ctap_cbor, vec![0xa1, 0x01, 0x60]);
    }

    #[test]
    fn iuvpaa_request_decode() {
        let req = RdpewaRequest {
            command: RpcCommand::Iuvpaa,
            flags: 0,
            rp_id: None,
            timeout_ms: 60_000,
            transaction_id: sample_tx(),
            client_data_json: None,
            webauthn_para: None,
            request_body: Vec::new(),
            raw: BTreeMap::new(),
        };
        let encoded = req.encode().unwrap();
        let decoded = RdpewaRequest::decode(&encoded).unwrap();
        assert_eq!(decoded.command, RpcCommand::Iuvpaa);
        assert_eq!(decoded.timeout_ms, 60_000);
    }

    #[test]
    fn webauthn_response_payload_roundtrip() {
        let payload = WebAuthnResponsePayload {
            device_info: DeviceInfo {
                provider_type: String::from("Platform"),
                provider_name: String::from("test"),
                ..DeviceInfo::default()
            },
            status: 0,
            response: vec![0x00, 0xa0],
        };
        let encoded = payload.encode().unwrap();
        let decoded = WebAuthnResponsePayload::decode(&encoded).unwrap();
        assert_eq!(decoded, payload);
    }
}
