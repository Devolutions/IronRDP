//! Backend that forwards requests to Windows App's 32-bit `RdpTwainProxy.exe` over its named pipe.
//!
//! The proxy loads `twain_32.dll`, so it reaches the 32-bit-only data sources a 64-bit process cannot load. It picks the
//! scanner itself, from policy or the user's last choice in Windows App. See [`crate::proxy_frame`] for the framing.

use core::time::Duration;
use std::path::PathBuf;
use std::time::Instant;

use ironrdp_core::{decode, encode_vec};
use ironrdp_rdptwain::twain::{TwainRequest, TwainResponse};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{PIPE_READMODE_MESSAGE, SetNamedPipeHandleState, WaitNamedPipeW};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::core::HSTRING;

use crate::proxy_frame::{Attachment, attach_request, parse_attach_response, with_trailer};
use crate::worker::Backend;

/// How long to wait for a freshly started proxy to create its pipe.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response accepted from the proxy.
const MAX_RESPONSE_SIZE: usize = 256 * 1024 * 1024;

/// Runs requests on `RdpTwainProxy.exe`.
pub(crate) struct Proxy {
    path: PathBuf,
    attachment: Option<Attachment>,
    child: Option<std::process::Child>,
}

impl Proxy {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            attachment: None,
            child: None,
        }
    }

    /// Attaches to the proxy, starting it when its pipe does not exist.
    fn attach(&mut self) -> Option<Attachment> {
        if let Some(attachment) = self.attachment {
            return Some(attachment);
        }
        let pipe = pipe_name()?;
        if !wait_for_pipe(&pipe, Duration::ZERO) {
            // The Windows client starts the proxy with its own process ID on the command line.
            // UNTESTED: the command line and the attach exchange follow the reverse-engineered proxy; check against a
            // new Windows App release when changing them.
            info!(path = %self.path.display(), "Starting the TWAIN proxy");
            match std::process::Command::new(&self.path)
                .arg(std::process::id().to_string())
                .spawn()
            {
                Ok(child) => self.child = Some(child),
                Err(error) => {
                    warn!(%error, "Failed to start the TWAIN proxy");
                    return None;
                }
            }
            if !wait_for_pipe(&pipe, START_TIMEOUT) {
                warn!("The TWAIN proxy did not create its pipe");
                return None;
            }
        }
        let response = exchange(&pipe, &attach_request(std::process::id()))?;
        let attachment = parse_attach_response(&response);
        match attachment {
            Some(attachment) => debug!(attachment.attachment_id, "Attached to the TWAIN proxy"),
            None => warn!("The TWAIN proxy refused the attachment"),
        }
        self.attachment = attachment;
        attachment
    }
}

impl Backend for Proxy {
    fn run(&mut self, request: TwainRequest) -> Option<TwainResponse> {
        let operation = request.operation();
        let failure = Some(TwainResponse::failure(operation));
        let Some(attachment) = self.attach() else {
            return failure;
        };
        let Ok(frame) = encode_vec(&request) else {
            return failure;
        };
        let (Some(forwarded), Some(pipe)) = (with_trailer(&frame, attachment), pipe_name()) else {
            return failure;
        };
        let Some(response) = exchange(&pipe, &forwarded) else {
            // The proxy may have exited; attach again on the next request.
            self.attachment = None;
            return failure;
        };
        match decode::<TwainResponse>(&response) {
            Ok(response) if response.operation() == operation => Some(response),
            _ => {
                warn!(?operation, "The TWAIN proxy sent an unexpected response");
                failure
            }
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        // The proxy watches the attached process and detaches it when it exits; a proxy started here stays up for
        // other sessions, as Windows App leaves it.
        self.child.take();
    }
}

/// Returns `\\.\pipe\TWAIN_REDIRECTOR_<session ID>` for the session of this process.
fn pipe_name() -> Option<String> {
    let mut session_id = 0;
    // SAFETY: `session_id` is writable.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }.ok()?;
    Some(format!(r"\\.\pipe\TWAIN_REDIRECTOR_{session_id}"))
}

/// Waits up to `timeout` for the pipe to accept a connection.
fn wait_for_pipe(pipe: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let name = HSTRING::from(pipe);
    loop {
        // SAFETY: The name is a valid string; WaitNamedPipe fails at once when the pipe does not exist.
        if unsafe { WaitNamedPipeW(&name, 1000) }.as_bool() {
            return true;
        }
        if deadline <= Instant::now() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct PipeHandle(HANDLE);

impl Drop for PipeHandle {
    fn drop(&mut self) {
        // SAFETY: The handle is owned and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Sends `request` on a new connection to the pipe and returns the response message.
fn exchange(pipe: &str, request: &[u8]) -> Option<Vec<u8>> {
    // SAFETY: Opens an existing pipe by name with no security attributes.
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(pipe),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    let handle = match handle {
        Ok(handle) => PipeHandle(handle),
        Err(error) => {
            warn!(%error, "Failed to connect to the TWAIN proxy");
            return None;
        }
    };
    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: The handle is an open pipe client and `mode` outlives the call.
    unsafe { SetNamedPipeHandleState(handle.0, Some(&mode), None, None) }.ok()?;
    let mut written = 0u32;
    // SAFETY: The request is readable and `written` is writable.
    unsafe { WriteFile(handle.0, Some(request), Some(&mut written), None) }.ok()?;

    let mut response = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        // SAFETY: The chunk is writable and `read` is writable.
        let result = unsafe { ReadFile(handle.0, Some(&mut chunk), Some(&mut read), None) };
        response.extend_from_slice(&chunk[..usize::try_from(read).unwrap_or(0).min(chunk.len())]);
        if MAX_RESPONSE_SIZE < response.len() {
            warn!("The TWAIN proxy response is too large");
            return None;
        }
        match result {
            Ok(()) => return Some(response),
            Err(error) if error.code() == ERROR_MORE_DATA.to_hresult() => {}
            Err(error) => {
                warn!(%error, "Failed to read from the TWAIN proxy");
                return None;
            }
        }
    }
}
