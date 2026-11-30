//! Pure-Rust client for WindowsSandboxServer `sandboxserver.SandboxCore`.
//!
//! Speaks unary gRPC over HTTP/2 on the per-user named pipe:
//! - Newer `MicrosoftWindows.WindowsSandbox` builds (e.g. `0.8.114.0`):
//!   `\\.\pipe\wsandbox\<md5(TokenUser) as .NET Guid>-<md5(TokenOwner) as .NET Guid>`
//! - Legacy single-GUID layout:
//!   `\\.\pipe\wsandbox\<md5(TokenUser) as .NET Guid>`
//!
//! No .NET runtime or helper process is required.

use core::time::Duration;

use anyhow::{Context as _, bail};
use bytes::{BufMut as _, Bytes, BytesMut};
use http::{Method, Request, StatusCode};
use md5::{Digest as _, Md5};
use tokio::net::windows::named_pipe::ClientOptions;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, PSID, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PWSTR;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PIPE_BUSY_RETRY: Duration = Duration::from_millis(50);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const START_SANDBOX_TIMEOUT: Duration = Duration::from_secs(120);
/// `ERROR_FILE_NOT_FOUND` — pipe path does not exist (try legacy fallback layout).
const ERROR_FILE_NOT_FOUND: i32 = 2;
/// `ERROR_PIPE_BUSY` — another client still holds the pipe instance.
const ERROR_PIPE_BUSY: i32 = 231;
/// `CO_E_APPSINGLEUSE` — the Windows Sandbox policy permits only one active VM.
const CO_E_APPSINGLEUSE: i32 = -2_147_221_002;

/// Resolve candidate per-user WindowsSandboxServer gRPC pipe paths in preference order.
///
/// Newer Store-delivered `MicrosoftWindows.WindowsSandbox` builds (observed on `0.8.114.0`,
/// Windows 11 26H2) compute `wsandbox\<md5(TokenUser)>-<md5(TokenOwner)>` in
/// `SandboxCommon.Grpc.GrpcServer.PipeName`, whereas earlier builds used only
/// `wsandbox\<md5(TokenUser)>`.
pub(crate) fn grpc_pipe_paths() -> anyhow::Result<[String; 2]> {
    let (user_sid, owner_sid) = current_user_and_owner_sid_strings()?;
    Ok(grpc_pipe_paths_for_sids(&user_sid, &owner_sid))
}

/// Hash a Windows SID string to a .NET `Guid(MD5(UTF-8(SID)))` mixed-endian string.
fn hash_sid_to_dotnet_guid(sid: &str) -> String {
    let digest = Md5::digest(sid.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest);
    guid_string_from_dotnet_bytes(&bytes)
}

/// Build candidate SandboxCore named-pipe paths in preference order (two-GUID first, then legacy single-GUID).
///
/// Current layout (`SandboxCommon.Grpc.GrpcServer.PipeName`):
/// `\\.\pipe\wsandbox\{Guid(MD5(UTF-8(TokenUser)))}-{Guid(MD5(UTF-8(TokenOwner)))}`.
/// Legacy layout:
/// `\\.\pipe\wsandbox\{Guid(MD5(UTF-8(TokenUser)))}`.
fn grpc_pipe_paths_for_sids(user_sid: &str, owner_sid: &str) -> [String; 2] {
    let user_guid = hash_sid_to_dotnet_guid(user_sid);
    let owner_guid = hash_sid_to_dotnet_guid(owner_sid);
    let legacy = format!(r"\\.\pipe\wsandbox\{user_guid}");
    let current = format!("{legacy}-{owner_guid}");
    [current, legacy]
}

/// `EnumerateSandboxVMs` → sandbox id list.
pub(crate) fn enumerate_sandbox_vms() -> anyhow::Result<Vec<String>> {
    let payload = block_on(unary("EnumerateSandboxVMs", &[], RPC_TIMEOUT))?;
    let (hr, ids, _) = parse_reply(&payload, ParseMode::Ids)?;
    ensure_ok(hr, "EnumerateSandboxVMs")?;
    Ok(ids)
}

/// `StartSandbox` → serialized `RdpClientConfig` for the new sandbox.
///
/// `recipe` is the Windows Sandbox configuration XML.
/// When omitted, the server uses its default recipe.
/// `sandbox_id` is optional; the server generates an ID when it is absent.
pub(crate) fn start_sandbox(recipe: Option<&str>, sandbox_id: Option<&str>) -> anyhow::Result<String> {
    let request = encode_start_sandbox_request(recipe, sandbox_id);
    let payload = block_on(unary("StartSandbox", &request, START_SANDBOX_TIMEOUT))?;
    let (hr, _, cfg) = parse_reply(&payload, ParseMode::Config)?;
    if hr == CO_E_APPSINGLEUSE {
        bail!("multiple Windows Sandbox instances are not permitted by this Windows build or license");
    }
    ensure_ok(hr, "StartSandbox")?;
    if cfg.is_empty() {
        bail!("empty RdpClientConfig from WindowsSandboxServer");
    }
    Ok(cfg)
}

/// `GetRdpClientConfig` → serialized RdpClientConfig XML.
pub(crate) fn get_rdp_client_config_xml(sandbox_id: &str) -> anyhow::Result<String> {
    let req = encode_string_field(1, sandbox_id);
    let payload = block_on(unary("GetRdpClientConfig", &req, RPC_TIMEOUT))?;
    let (hr, _, cfg) = parse_reply(&payload, ParseMode::Config)?;
    ensure_ok(hr, "GetRdpClientConfig")?;
    if cfg.is_empty() {
        bail!("empty RdpClientConfig from WindowsSandboxServer");
    }
    Ok(cfg)
}

/// `ShutdownSandbox`.
pub(crate) fn shutdown_sandbox(sandbox_id: &str) -> anyhow::Result<()> {
    let req = encode_string_field(1, sandbox_id);
    let payload = block_on(unary("ShutdownSandbox", &req, RPC_TIMEOUT))?;
    let (hr, _, _) = parse_reply(&payload, ParseMode::Config)?;
    ensure_ok(hr, "ShutdownSandbox")?;
    Ok(())
}

fn ensure_ok(hr: i32, method: &str) -> anyhow::Result<()> {
    if hr != 0 {
        bail!("{method} failed with hresult=0x{hr:08X}");
    }
    Ok(())
}

fn block_on<F, T>(fut: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    // Never call `Handle::block_on` on the outer `#[tokio::main]` runtime — that deadlocks.
    // Always drive the gRPC work on a nested current-thread runtime; when already inside
    // Tokio, park the worker with `block_in_place` first.
    let run = || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("create tokio runtime for Windows Sandbox gRPC")?;
        rt.block_on(fut)
    };

    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    }
}

async fn unary(method: &str, request_proto: &[u8], timeout: Duration) -> anyhow::Result<Vec<u8>> {
    let paths = grpc_pipe_paths()?;
    let stream = open_pipe(&paths).await?;

    let (sender, conn) = h2::client::Builder::new()
        .handshake(stream)
        .await
        .context("HTTP/2 handshake on WindowsSandboxServer pipe")?;
    let mut sender = sender;

    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let uri = format!("http://localhost/sandboxserver.SandboxCore/{method}");
    let request = Request::builder()
        .version(http::Version::HTTP_2)
        .method(Method::POST)
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("user-agent", "ironrdp-agent/grpc")
        .body(())
        .context("build gRPC request")?;

    let (response_future, mut send_stream) = sender.send_request(request, false).context("send gRPC headers")?;

    let mut frame = BytesMut::with_capacity(5 + request_proto.len());
    frame.put_u8(0); // not compressed
    frame.put_u32(u32::try_from(request_proto.len()).context("gRPC request too large")?);
    frame.extend_from_slice(request_proto);
    send_stream
        .send_data(frame.freeze(), true)
        .context("send gRPC request body")?;

    let response = tokio::time::timeout(timeout, response_future)
        .await
        .context("timeout waiting for gRPC response headers")?
        .context("await gRPC response headers")?;
    if response.status() != StatusCode::OK {
        bail!("WindowsSandboxServer HTTP status {} for {method}", response.status());
    }

    let mut body = response.into_body();
    let mut data = BytesMut::new();
    loop {
        let next = tokio::time::timeout(timeout, body.data())
            .await
            .context("timeout reading gRPC response body")?;
        match next {
            Some(chunk) => {
                let chunk = chunk.context("read gRPC response body")?;
                let len = chunk.len();
                data.extend_from_slice(&chunk);
                let _ = body.flow_control().release_capacity(len);
            }
            None => break,
        }
    }

    if let Some(trailers) = tokio::time::timeout(timeout, body.trailers())
        .await
        .context("timeout reading gRPC trailers")?
        .context("read gRPC trailers")?
    {
        if let Some(status) = trailers.get("grpc-status") {
            let status = status.to_str().unwrap_or("");
            if status != "0" {
                let message = trailers.get("grpc-message").and_then(|v| v.to_str().ok()).unwrap_or("");
                bail!("gRPC {method} status={status} {message}");
            }
        }
    }

    // Drop streams before joining so the server can finish the connection cleanly.
    drop(send_stream);
    drop(sender);
    let _ = tokio::time::timeout(Duration::from_secs(2), conn_task).await;

    decode_grpc_message(data.freeze())
}

async fn open_pipe(paths: &[String; 2]) -> anyhow::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    for path in paths {
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        loop {
            match ClientOptions::new().open(path) {
                Ok(stream) => return Ok(stream),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    if deadline <= tokio::time::Instant::now() {
                        return Err(err).context(format!(
                            "open WindowsSandboxServer pipe {path} (still busy after timeout)"
                        ));
                    }
                    tokio::time::sleep(PIPE_BUSY_RETRY).await;
                }
                Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => break,
                Err(err) => {
                    return Err(err).context(format!(
                        "open WindowsSandboxServer pipe {path} (is Windows Sandbox / WindowsSandboxServer running?)"
                    ));
                }
            }
        }
    }

    let [primary, fallback] = paths;
    Err(std::io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND)).context(format!(
        "open WindowsSandboxServer pipe (tried {primary}, {fallback}; is Windows Sandbox / WindowsSandboxServer running?)"
    ))
}

fn decode_grpc_message(data: Bytes) -> anyhow::Result<Vec<u8>> {
    if data.len() < 5 {
        bail!(
            "truncated gRPC response ({} bytes); expected length-prefixed message",
            data.len()
        );
    }
    if data[0] != 0 {
        bail!("compressed gRPC responses are not supported");
    }
    let len =
        usize::try_from(u32::from_be_bytes(data[1..5].try_into().expect("5 bytes"))).context("gRPC message length")?;
    let body = data
        .get(5..5 + len)
        .with_context(|| format!("gRPC message claims {len} bytes, have {}", data.len().saturating_sub(5)))?;
    Ok(body.to_vec())
}

#[derive(Clone, Copy)]
enum ParseMode {
    Ids,
    Config,
}

/// Parse SandboxCore reply messages (`hresult` sfixed32 field 1, string field 2).
fn parse_reply(data: &[u8], mode: ParseMode) -> anyhow::Result<(i32, Vec<String>, String)> {
    let mut i = 0;
    let mut hr = 0i32;
    let mut ids = Vec::new();
    let mut cfg = String::new();

    while i < data.len() {
        let (tag, ni) = read_varint(data, i)?;
        i = ni;
        let field = tag >> 3;
        let wire = tag & 7;

        match (field, wire) {
            (1, 5) => {
                // sfixed32
                if i + 4 > data.len() {
                    bail!("truncated sfixed32 hresult");
                }
                hr = i32::from_le_bytes(data[i..i + 4].try_into().expect("4 bytes"));
                i += 4;
            }
            (2, 2) => {
                let (len, ni) = read_varint(data, i)?;
                i = ni;
                let len = usize::try_from(len).context("string field length")?;
                if i + len > data.len() {
                    bail!("truncated protobuf string field");
                }
                let s = core::str::from_utf8(&data[i..i + len]).context("protobuf string utf-8")?;
                i += len;
                match mode {
                    ParseMode::Ids => ids.push(s.to_owned()),
                    ParseMode::Config => cfg = s.to_owned(),
                }
            }
            (_, 0) => {
                let (_, ni) = read_varint(data, i)?;
                i = ni;
            }
            (_, 1) => {
                i = i.checked_add(8).context("skip fixed64")?;
            }
            (_, 2) => {
                let (len, ni) = read_varint(data, i)?;
                i = ni
                    .checked_add(usize::try_from(len).context("skip len")?)
                    .context("skip len")?;
            }
            (_, 5) => {
                i = i.checked_add(4).context("skip fixed32")?;
            }
            _ => bail!("unsupported protobuf wire type {wire} for field {field}"),
        }
    }

    Ok((hr, ids, cfg))
}

fn encode_string_field(field_number: u32, value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + value.len());
    write_varint(u64::from((field_number << 3) | 2), &mut out);
    write_varint(u64::try_from(value.len()).expect("usize fits u64"), &mut out);
    out.extend_from_slice(value.as_bytes());
    out
}

fn encode_start_sandbox_request(recipe: Option<&str>, sandbox_id: Option<&str>) -> Vec<u8> {
    let mut request = Vec::new();
    if let Some(recipe) = recipe {
        request.extend_from_slice(&encode_string_field(1, recipe));
    }
    if let Some(sandbox_id) = sandbox_id {
        request.extend_from_slice(&encode_string_field(2, sandbox_id));
    }
    request
}

fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).expect("7-bit fits u8");
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
            out.push(byte);
        } else {
            out.push(byte);
            break;
        }
    }
}

fn read_varint(data: &[u8], mut i: usize) -> anyhow::Result<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(i).context("truncated protobuf varint")?;
        i += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok((result, i));
        }
        shift += 7;
        if shift > 63 {
            bail!("protobuf varint too long");
        }
    }
}

/// Match .NET `new Guid(md5Bytes).ToString()` layout (mixed endian).
fn guid_string_from_dotnet_bytes(b: &[u8; 16]) -> String {
    let d1 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let d2 = u16::from_le_bytes([b[4], b[5]]);
    let d3 = u16::from_le_bytes([b[6], b[7]]);
    format!(
        "{d1:08x}-{d2:04x}-{d3:04x}-{b8:02x}{b9:02x}-{b10:02x}{b11:02x}{b12:02x}{b13:02x}{b14:02x}{b15:02x}",
        b8 = b[8],
        b9 = b[9],
        b10 = b[10],
        b11 = b[11],
        b12 = b[12],
        b13 = b[13],
        b14 = b[14],
        b15 = b[15],
    )
}

fn current_user_and_owner_sid_strings() -> anyhow::Result<(String, String)> {
    let mut token = HANDLE::default();
    // SAFETY: pseudo-handle for the calling process; never closed.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `token` out-param is written only on success.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token).context("OpenProcessToken for current token SIDs")?;
    }

    let result = (|| {
        let user_sid = token_sid_string(token, TokenUser, "TokenUser", size_of::<TOKEN_USER>(), |buf| {
            // SAFETY: `token_sid_string` verified `size_of::<TOKEN_USER>() <= buf.len()` after `GetTokenInformation`.
            unsafe { buf.as_ptr().cast::<TOKEN_USER>().read_unaligned().User.Sid }
        })?;
        let owner_sid = token_sid_string(token, TokenOwner, "TokenOwner", size_of::<TOKEN_OWNER>(), |buf| {
            // SAFETY: `token_sid_string` verified `size_of::<TOKEN_OWNER>() <= buf.len()` after `GetTokenInformation`.
            unsafe { buf.as_ptr().cast::<TOKEN_OWNER>().read_unaligned().Owner }
        })?;
        Ok((user_sid, owner_sid))
    })();

    // SAFETY: `token` owned exclusively by us from `OpenProcessToken`.
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

fn token_sid_string(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    label: &str,
    min_len: usize,
    extract_sid: fn(&[u8]) -> PSID,
) -> anyhow::Result<String> {
    let mut len = 0u32;
    // SAFETY: probe call with null buffer; only `len` is written.
    unsafe {
        let _ = GetTokenInformation(token, class, None, 0, &mut len);
    }
    if len == 0 {
        bail!("GetTokenInformation returned zero length for {label}");
    }

    let buf_len = usize::try_from(len).with_context(|| format!("{label} buffer length"))?;
    let mut buf = vec![0u8; buf_len];
    // SAFETY: buffer is at least `len` bytes; API writes the requested token struct into it.
    unsafe { GetTokenInformation(token, class, Some(buf.as_mut_ptr().cast()), len, &mut len) }
        .with_context(|| format!("GetTokenInformation({label})"))?;

    let written_len = usize::try_from(len).with_context(|| format!("{label} returned length"))?;
    if !(min_len <= written_len && written_len <= buf.len()) {
        bail!("GetTokenInformation({label}) returned truncated buffer");
    }

    let sid_ptr = extract_sid(&buf[..written_len]);
    let mut sid_raw = PWSTR::null();
    // SAFETY: `sid_ptr` points into `buf`, which lives across `ConvertSidToStringSidW`.
    unsafe { ConvertSidToStringSidW(sid_ptr, &mut sid_raw) }.context("ConvertSidToStringSidW")?;

    // SAFETY: `sid_raw` is a valid NUL-terminated wide string from ConvertSidToStringSidW.
    let sid = unsafe { sid_raw.to_string() }.context("SID UTF-16 to string")?;
    // SAFETY: string was allocated by ConvertSidToStringSidW; free with LocalFree.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sid_raw.as_ptr().cast())));
    }
    Ok(sid)
}

/// Pull a local-name element value from RdpClientConfig XML (namespace-tolerant).
pub(crate) fn xml_local_value(xml: &str, local_name: &str) -> String {
    let bytes = xml.as_bytes();
    let name = local_name.as_bytes();
    let mut i = 0;
    while i + name.len() + 2 < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if j < bytes.len() && bytes[j] == b'/' {
            i += 1;
            continue;
        }
        let name_start = j;
        while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/') {
            j += 1;
        }
        let token = &bytes[name_start..j];
        let local = match token.iter().rposition(|&c| c == b':') {
            Some(p) => &token[p + 1..],
            None => token,
        };
        if local != name {
            i += 1;
            continue;
        }
        while j < bytes.len() && bytes[j] != b'>' {
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        if j > 0 && bytes[j - 1] == b'/' {
            return String::new();
        }
        let content_start = j + 1;
        // Unprefixed close tag: </LocalName>
        let end_marker = {
            let mut m = Vec::with_capacity(local_name.len() + 3);
            m.extend_from_slice(b"</");
            m.extend_from_slice(name);
            m.push(b'>');
            m
        };
        if let Some(rel) = find_bytes(&bytes[content_start..], &end_marker) {
            return bytes_to_trimmed_string(&bytes[content_start..content_start + rel]);
        }
        // Prefixed close tag: </ns:LocalName>
        let close_suffix = {
            let mut m = Vec::with_capacity(local_name.len() + 1);
            m.extend_from_slice(name);
            m.push(b'>');
            m
        };
        if let Some(rel) = find_bytes(&bytes[content_start..], &close_suffix) {
            let abs = content_start + rel;
            if let Some(lt) = rfind_bytes(&bytes[..abs], b"</") {
                if lt + 2 <= abs && lt >= content_start.saturating_sub(1) {
                    return bytes_to_trimmed_string(&bytes[content_start..lt]);
                }
            }
        }
        i += 1;
    }
    String::new()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn bytes_to_trimmed_string(bytes: &[u8]) -> String {
    let s = core::str::from_utf8(bytes).unwrap_or("");
    s.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_matches_dotnet_md5_layout() {
        // Live sample: MD5(SID) → 4b6a999d-8a64-9e3b-dc96-aefb3c47388b
        let md5 = [
            0x9d, 0x99, 0x6a, 0x4b, 0x64, 0x8a, 0x3b, 0x9e, 0xdc, 0x96, 0xae, 0xfb, 0x3c, 0x47, 0x38, 0x8b,
        ];
        assert_eq!(
            guid_string_from_dotnet_bytes(&md5),
            "4b6a999d-8a64-9e3b-dc96-aefb3c47388b"
        );
    }

    // oracle: reference live Windows 11 capture of legacy `\\.\pipe\wsandbox\{guid}` where EnumerateSandboxVMs succeeded
    // Catches dropping the legacy single-GUID fallback candidate or breaking the MD5(UTF-8(TokenUser)) .NET Guid layout.
    #[test]
    fn grpc_pipe_paths_include_legacy_single_guid_candidate() {
        const SID: &str = "S-1-12-1-3573885804-1222524852-3860206477-1718224648";
        let [_current, legacy] = grpc_pipe_paths_for_sids(SID, SID);
        assert_eq!(legacy, r"\\.\pipe\wsandbox\4b6a999d-8a64-9e3b-dc96-aefb3c47388b");
    }

    // oracle: reference live host capture (`\\.\pipe\` listing) and `SandboxCommon.Grpc.GrpcServer.PipeName` on Windows 11 26H2 (Build 26300.9974), MicrosoftWindows.WindowsSandbox 0.8.114.0 (elevated, TokenOwner = S-1-5-32-544)
    // Independent .NET `new Guid(MD5.HashData(Encoding.UTF8.GetBytes(sid)))` breakdown:
    // TokenUser MD5 is `f05077dfa5cbd6ffbd92f9c4126daf4b` -> `df7750f0-cba5-ffd6-bd92-f9c4126daf4b`.
    // TokenOwner MD5 is `45c4a1c3e0afd788bd814130ffc120e8` -> `c3a1c445-afe0-88d7-bd81-4130ffc120e8`.
    // Catches hashing TokenUser twice, swapping user/owner order, or ranking legacy ahead of two-GUID.
    #[test]
    fn grpc_pipe_paths_with_distinct_owner_match_elevated_windows_sandbox_server() {
        const USER_SID: &str = "S-1-5-21-1836277193-1273758988-2127231066-1001";
        const OWNER_SID: &str = "S-1-5-32-544";
        assert_eq!(
            grpc_pipe_paths_for_sids(USER_SID, OWNER_SID),
            [
                r"\\.\pipe\wsandbox\df7750f0-cba5-ffd6-bd92-f9c4126daf4b-c3a1c445-afe0-88d7-bd81-4130ffc120e8"
                    .to_owned(),
                r"\\.\pipe\wsandbox\df7750f0-cba5-ffd6-bd92-f9c4126daf4b".to_owned(),
            ]
        );
    }

    // oracle: reference live host capture (`[IO.Directory]::GetFiles('\\.\pipe\')`) on Windows 11 26H2 (Build 26300.9974), MicrosoftWindows.WindowsSandbox 0.8.114.0 (non-elevated, TokenUser == TokenOwner)
    // `SandboxCommon.Grpc.GrpcServer.PipeName` always formats `{user_guid}-{owner_guid}`, repeating
    // `df7750f0-cba5-ffd6-bd92-f9c4126daf4b` (MD5 `f05077dfa5cbd6ffbd92f9c4126daf4b`) for non-elevated tokens.
    // Catches collapsing equal SIDs into a single GUID or dropping the `-` separator on non-elevated hosts.
    #[test]
    fn grpc_pipe_paths_with_same_user_and_owner_repeat_guid_first() {
        const SID: &str = "S-1-5-21-1836277193-1273758988-2127231066-1001";
        assert_eq!(
            grpc_pipe_paths_for_sids(SID, SID),
            [
                r"\\.\pipe\wsandbox\df7750f0-cba5-ffd6-bd92-f9c4126daf4b-df7750f0-cba5-ffd6-bd92-f9c4126daf4b"
                    .to_owned(),
                r"\\.\pipe\wsandbox\df7750f0-cba5-ffd6-bd92-f9c4126daf4b".to_owned(),
            ]
        );
    }

    fn unique_test_pipe_pair(tag: &str) -> [String; 2] {
        use core::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        [
            format!(r"\\.\pipe\ironrdp-agent-test-{tag}-{pid}-{n}-primary"),
            format!(r"\\.\pipe\ironrdp-agent-test-{tag}-{pid}-{n}-legacy"),
        ]
    }

    // oracle: mutant open_pipe flipping candidate order connects to the legacy pipe when both exist
    #[tokio::test]
    async fn open_pipe_prefers_primary_candidate_over_legacy() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let paths = unique_test_pipe_pair("prefer-primary");
        let primary_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&paths[0])
            .expect("create primary test pipe");
        let _legacy_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&paths[1])
            .expect("create legacy test pipe");

        let client = open_pipe(&paths).await.expect("open primary pipe");
        tokio::time::timeout(Duration::from_secs(2), primary_server.connect())
            .await
            .expect("primary server should observe connection")
            .expect("accept primary pipe connection");
        drop(client);
    }

    // oracle: mutant open_pipe failing on ERROR_FILE_NOT_FOUND instead of trying the fallback breaks legacy hosts
    #[tokio::test]
    async fn open_pipe_falls_back_to_legacy_when_primary_missing() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let paths = unique_test_pipe_pair("fallback-legacy");
        let legacy_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&paths[1])
            .expect("create legacy test pipe");

        let client = open_pipe(&paths).await.expect("fall back to legacy pipe");
        tokio::time::timeout(Duration::from_secs(2), legacy_server.connect())
            .await
            .expect("legacy server should observe fallback connection")
            .expect("accept legacy pipe connection");
        drop(client);
    }

    // oracle: mutant open_pipe omitting either attempted candidate hides which pipe layout failed
    #[tokio::test]
    async fn open_pipe_lists_all_tried_candidates_when_both_missing() {
        let paths = unique_test_pipe_pair("both-missing");
        let err = open_pipe(&paths).await.expect_err("missing pipes must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains(&paths[0]), "error should list primary pipe: {msg}");
        assert!(msg.contains(&paths[1]), "error should list legacy pipe: {msg}");
        let io_err = err
            .root_cause()
            .downcast_ref::<std::io::Error>()
            .expect("root cause should be io::Error");
        assert_eq!(io_err.raw_os_error(), Some(ERROR_FILE_NOT_FOUND));
    }

    #[test]
    fn xml_local_value_reads_elements() {
        let xml = "<?xml version=\"1.0\"?><RdpClientConfig xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><VMId>606cf61b-dd6c-4d4c-8700-4af99a73f7ab</VMId><Username>WDAGUtilityAccount</Username><Password>secret</Password><RdpTransport>NamedPipe</RdpTransport><ClipboardRedirection>true</ClipboardRedirection></RdpClientConfig>";
        assert_eq!(xml_local_value(xml, "VMId"), "606cf61b-dd6c-4d4c-8700-4af99a73f7ab");
        assert_eq!(xml_local_value(xml, "Username"), "WDAGUtilityAccount");
        assert_eq!(xml_local_value(xml, "Password"), "secret");
        assert_eq!(xml_local_value(xml, "RdpTransport"), "NamedPipe");
        assert_eq!(xml_local_value(xml, "ClipboardRedirection"), "true");
    }

    #[test]
    fn parse_config_reply_sfixed32_and_string() {
        // field1 sfixed32=0 (tag 13), field2 string "hi" (tag 18)
        let mut msg = vec![13, 0, 0, 0, 0, 18];
        write_varint(2, &mut msg);
        msg.extend_from_slice(b"hi");
        let (hr, _, cfg) = parse_reply(&msg, ParseMode::Config).unwrap();
        assert_eq!(hr, 0);
        assert_eq!(cfg, "hi");
    }

    #[test]
    fn start_request_encodes_optional_recipe_and_id() {
        assert_eq!(encode_start_sandbox_request(None, None), b"");
        assert_eq!(
            encode_start_sandbox_request(Some("<Configuration/>"), None),
            b"\x0a\x10<Configuration/>"
        );
        assert_eq!(
            encode_start_sandbox_request(None, Some("sandbox-id")),
            b"\x12\nsandbox-id"
        );
        assert_eq!(
            encode_start_sandbox_request(Some("<Configuration/>"), Some("sandbox-id")),
            b"\x0a\x10<Configuration/>\x12\nsandbox-id"
        );
    }
}
