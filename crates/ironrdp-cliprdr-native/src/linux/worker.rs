//! Serializes the CLIPRDR request/response stream and OS clipboard events.

use core::time::Duration;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Instant;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp_cliprdr::loop_detector::{ClipboardSource, LoopDetector};
use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, FormatDataResponse};
use ironrdp_cliprdr_format::bitmap;
use ironrdp_core::IntoOwned as _;
use tracing::{debug, warn};

use super::os::{OsClipboard, PNG, TEXT, Transfer};
use crate::data_control::find_mime_match;

pub const PASTE_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_TRANSFER_BYTES: usize = 100 * 1024 * 1024;
/// How long to wait before sending a rejected format list again.
pub const FORMAT_LIST_RETRY_DELAY: Duration = Duration::from_millis(100);
/// How many times a rejected format list is sent again before giving up.
pub const MAX_FORMAT_LIST_ATTEMPTS: u32 = 10;
const MAX_WAITERS: usize = 16;
/// How many unanswered format lists are remembered to pair responses with them.
const MAX_ADVERTISED: usize = 32;

#[derive(Debug)]
pub enum Command {
    AdvertiseLocal,
    LocalChanged,
    RemoteCopy(Vec<ClipboardFormat>),
    RemoteData(Option<Vec<u8>>),
    RenderLocal(ClipboardFormatId),
    FormatListResponse(bool),
    Paste(Transfer),
    Reset,
    Shutdown,
}

struct Pending {
    format: ClipboardFormatId,
    generation: u64,
    deadline: Instant,
    expired: bool,
    waiters: Vec<Transfer>,
}

struct Queued {
    deadline: Instant,
    transfer: Transfer,
}

pub struct Worker<O, P> {
    os: O,
    proxy: P,
    ready: bool,
    remote: Vec<ClipboardFormat>,
    owns_remote: bool,
    generation: u64,
    pending: Option<Pending>,
    queue: VecDeque<Queued>,
    cache: HashMap<ClipboardFormatId, Vec<u8>>,
    loops: LoopDetector,
    /// Generations of the format lists sent whose response is still due, oldest
    /// first. A Format List Response answers the oldest unanswered format list.
    advertised: VecDeque<u64>,
    /// Format lists dropped from the front of the queue when it was full, whose
    /// responses are still due and must be skipped.
    dropped_advertisements: usize,
    /// How many times the current generation's format list was sent again after
    /// a rejection.
    advertisement_attempts: u32,
    /// When the rejected format list of the current generation is due again.
    advertisement_retry_at: Option<Instant>,
}

impl<O: OsClipboard, P: ClipboardMessageProxy> Worker<O, P> {
    pub fn new(os: O, proxy: P) -> Self {
        Self {
            os,
            proxy,
            ready: false,
            remote: Vec::new(),
            owns_remote: false,
            generation: 0,
            pending: None,
            queue: VecDeque::new(),
            cache: HashMap::new(),
            loops: LoopDetector::new(),
            advertised: VecDeque::new(),
            dropped_advertisements: 0,
            advertisement_attempts: 0,
            advertisement_retry_at: None,
        }
    }

    pub fn run(mut self, receiver: &Receiver<Command>) {
        loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.expire(Instant::now());
        }
        let _ = self.os.clear();
    }

    pub fn handle(&mut self, command: Command) {
        match command {
            Command::AdvertiseLocal => {
                self.ready = true;
                if !self.owns_remote {
                    self.advertise_local();
                }
            }
            Command::LocalChanged => {
                // An OS event queued before offer() acknowledged our ownership
                // must not invalidate the selection that was just installed.
                if self.os.is_owner() {
                    return;
                }
                self.invalidate();
                self.revert_to_local();
            }
            Command::FormatListResponse(accepted) => self.format_list_response(accepted),
            Command::RemoteCopy(formats) => {
                self.invalidate();
                let mut mimes = Vec::new();
                if formats.iter().any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT) {
                    mimes.extend([TEXT.to_owned(), "text/plain".to_owned()]);
                }
                if formats
                    .iter()
                    .any(|f| matches!(f.id(), ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5))
                {
                    mimes.push(PNG.to_owned());
                }
                if mimes.is_empty() && !self.owns_remote {
                    // Nothing here can be rendered locally. Keep the user's local
                    // clipboard rather than replacing it with an owner that serves
                    // nothing. When an earlier remote copy is still on offer, the
                    // empty offer below withdraws its formats.
                    debug!("No supported format in the remote clipboard");
                    return;
                }
                self.remote = formats;
                self.owns_remote = true;
                if let Err(error) = self.os.offer(&mimes, self.generation) {
                    warn!(%error, "Could not advertise the remote clipboard");
                    let _ = self.os.clear();
                    // The peer's Format List was already acknowledged. Announcing the
                    // local formats supersedes it, so the peer stops treating its own
                    // content as available here.
                    self.revert_to_local();
                }
            }
            Command::Paste(transfer) => self.paste(transfer),
            Command::RemoteData(data) => self.remote_data(data),
            Command::RenderLocal(format) => self.render_local(format),
            Command::Reset => {
                self.invalidate();
                self.advertised.clear();
                self.dropped_advertisements = 0;
                self.pending = None;
                self.ready = false;
                self.remote.clear();
                if self.owns_remote {
                    let _ = self.os.clear();
                }
                self.owns_remote = false;
                self.loops.clear();
            }
            Command::Shutdown => {}
        }
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.queue.clear();
        self.cache.clear();
        self.advertisement_attempts = 0;
        self.advertisement_retry_at = None;
        if let Some(pending) = &mut self.pending {
            pending.waiters.clear();
        }
    }

    /// Drop the remote formats and announce what the local clipboard holds.
    fn revert_to_local(&mut self) {
        self.owns_remote = false;
        self.remote.clear();
        if self.ready {
            self.advertise_local();
        }
    }

    fn advertise_local(&mut self) {
        let local_mimes = self.os.mime_types();
        let mut formats = Vec::new();
        if find_mime_match(TEXT, &local_mimes).is_some() {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
        }
        if find_mime_match(PNG, &local_mimes).is_some() {
            formats.extend([
                ClipboardFormat::new(ClipboardFormatId::CF_DIB),
                ClipboardFormat::new(ClipboardFormatId::CF_DIBV5),
            ]);
        }
        if MAX_ADVERTISED <= self.advertised.len() {
            self.advertised.pop_front();
            self.dropped_advertisements += 1;
        }
        self.advertised.push_back(self.generation);
        self.advertisement_retry_at = None;
        self.proxy
            .send_clipboard_message(ClipboardMessage::SendInitiateCopy(formats));
    }

    /// Handle the remote's answer to the oldest unanswered format list.
    ///
    /// A rejection is commonly transient: the remote clipboard can be busy for
    /// a moment. Sending the same format list again recovers the copy without
    /// waiting for another local clipboard change.
    fn format_list_response(&mut self, accepted: bool) {
        let Some(generation) = self.take_advertisement() else {
            return;
        };
        if generation != self.generation {
            // The answer belongs to a local clipboard this one already replaced.
            return;
        }
        if accepted {
            self.advertisement_attempts = 0;
            self.advertisement_retry_at = None;
            return;
        }
        if self.owns_remote || !self.ready {
            return;
        }
        if MAX_FORMAT_LIST_ATTEMPTS <= self.advertisement_attempts {
            warn!(
                generation,
                attempts = self.advertisement_attempts,
                "Remote kept rejecting our format list, no longer sending it again"
            );
            self.advertisement_retry_at = None;
            return;
        }
        self.advertisement_attempts += 1;
        self.advertisement_retry_at = Some(Instant::now() + FORMAT_LIST_RETRY_DELAY);
        debug!(
            generation,
            attempt = self.advertisement_attempts,
            "Remote rejected our format list, sending it again shortly"
        );
    }

    /// Take the generation of the format list the next response answers.
    fn take_advertisement(&mut self) -> Option<u64> {
        if self.dropped_advertisements != 0 {
            self.dropped_advertisements -= 1;
            return None;
        }
        self.advertised.pop_front()
    }

    /// Send the current local format list again once its retry is due.
    fn retry_format_list(&mut self, now: Instant) {
        let Some(deadline) = self.advertisement_retry_at else {
            return;
        };
        if now < deadline {
            return;
        }
        self.advertisement_retry_at = None;
        if self.owns_remote || !self.ready {
            return;
        }
        self.advertise_local();
    }

    fn paste(&mut self, transfer: Transfer) {
        if !self.owns_remote || transfer.generation() != self.generation {
            return;
        }
        let has = |id| self.remote.iter().any(|f| f.id() == id);
        let format =
            if transfer.mime_type().split(';').next() == Some("text/plain") && has(ClipboardFormatId::CF_UNICODETEXT) {
                ClipboardFormatId::CF_UNICODETEXT
            } else if transfer.mime_type() == PNG && has(ClipboardFormatId::CF_DIBV5) {
                ClipboardFormatId::CF_DIBV5
            } else if transfer.mime_type() == PNG && has(ClipboardFormatId::CF_DIB) {
                ClipboardFormatId::CF_DIB
            } else {
                return;
            };
        if let Some(data) = self.cache.get(&format) {
            transfer.finish(Some(data.clone()));
            return;
        }
        if let Some(pending) = &mut self.pending {
            if pending.expired || MAX_WAITERS <= pending.waiters.len() + self.queue.len() {
                return;
            }
            if pending.generation == self.generation && pending.format == format {
                pending.waiters.push(transfer);
            } else {
                self.queue.push_back(Queued {
                    deadline: Instant::now() + PASTE_TIMEOUT,
                    transfer,
                });
            }
        } else {
            self.start(format, transfer);
        }
    }

    fn start(&mut self, format: ClipboardFormatId, transfer: Transfer) {
        self.pending = Some(Pending {
            format,
            generation: self.generation,
            deadline: Instant::now() + PASTE_TIMEOUT,
            expired: false,
            waiters: vec![transfer],
        });
        self.proxy
            .send_clipboard_message(ClipboardMessage::SendInitiatePaste(format));
    }

    /// Expire OS waiters, but keep the outstanding wire request until its reply arrives.
    /// [MS-RDPECLIP 2.2.5.2] has no response identifier, so starting another request
    /// after a timeout would misinterpret the late reply as the new clipboard content.
    /// Also re-sends a rejected local format list once its retry is due.
    ///
    /// [MS-RDPECLIP 2.2.5.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeclip/28c193b8-4cec-413e-a07b-9235e5e15f6b
    pub fn expire(&mut self, now: Instant) {
        if let Some(pending) = &mut self.pending {
            if pending.deadline <= now {
                pending.expired = true;
                pending.waiters.clear();
            }
        }
        self.queue.retain(|queued| now < queued.deadline);
        self.retry_format_list(now);
    }

    fn remote_data(&mut self, data: Option<Vec<u8>>) {
        let Some(pending) = self.pending.take() else {
            debug!("Discarding an unsolicited clipboard response");
            return;
        };
        if !pending.expired
            && Instant::now() < pending.deadline
            && pending.generation == self.generation
            && self.owns_remote
        {
            let decoded = data.filter(|data| data.len() <= MAX_TRANSFER_BYTES).and_then(|data| {
                let result = match pending.format {
                    ClipboardFormatId::CF_UNICODETEXT => FormatDataResponse::new_data(data.as_slice())
                        .to_unicode_string()
                        .map(String::into_bytes)
                        .map_err(|error| error.to_string()),
                    ClipboardFormatId::CF_DIB => bitmap::dib_to_png(&data).map_err(|error| error.to_string()),
                    ClipboardFormatId::CF_DIBV5 => bitmap::dibv5_to_png(&data).map_err(|error| error.to_string()),
                    _ => return None,
                };
                match result {
                    Ok(data) => Some(data),
                    Err(error) => {
                        warn!(%error, "Could not decode the remote clipboard");
                        None
                    }
                }
            });
            if let Some(data) = &decoded {
                self.loops
                    .record_content(data, ClipboardSource::Remote, crate::native_now_ms());
                self.cache.insert(pending.format, data.clone());
            }
            for transfer in pending.waiters {
                transfer.finish(decoded.clone());
            }
        }
        while self.pending.is_none() {
            let Some(queued) = self.queue.pop_front() else {
                break;
            };
            if Instant::now() < queued.deadline {
                self.paste(queued.transfer);
            }
        }
    }

    fn render_local(&mut self, format: ClipboardFormatId) {
        let result = (|| -> Result<Vec<u8>, String> {
            if self.owns_remote {
                return Err("local clipboard selection was replaced".into());
            }
            let mime = match format {
                ClipboardFormatId::CF_UNICODETEXT => TEXT,
                ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5 => PNG,
                _ => return Err("unsupported clipboard format".into()),
            };
            let data = self.os.read(mime)?.ok_or("clipboard format is no longer available")?;
            if MAX_TRANSFER_BYTES < data.len() {
                return Err("clipboard data exceeds the size limit".into());
            }
            // Native APIs suppress our own selection events. This also stops a
            // clipboard manager that republishes recently received content.
            if self
                .loops
                .would_cause_content_loop(&data, ClipboardSource::Local, crate::native_now_ms())
            {
                return Err("clipboard content would echo a recent remote paste".into());
            }
            self.loops
                .record_content(&data, ClipboardSource::Local, crate::native_now_ms());
            match format {
                ClipboardFormatId::CF_UNICODETEXT => {
                    let text = core::str::from_utf8(&data).map_err(|error| error.to_string())?;
                    let units = text.encode_utf16().count().saturating_add(1);
                    if MAX_TRANSFER_BYTES / 2 < units {
                        return Err("encoded clipboard text exceeds the size limit".into());
                    }
                    Ok(FormatDataResponse::new_unicode_string(text).into_data().into_owned())
                }
                ClipboardFormatId::CF_DIB => bitmap::png_to_cf_dib(&data).map_err(|error| error.to_string()),
                ClipboardFormatId::CF_DIBV5 => bitmap::png_to_cf_dibv5(&data).map_err(|error| error.to_string()),
                _ => Err("unsupported clipboard format".into()),
            }
        })();
        let response = match result {
            Ok(data) => FormatDataResponse::new_data(data).into_owned(),
            Err(error) => {
                debug!(%error, "Could not render the local clipboard");
                FormatDataResponse::new_error()
            }
        };
        self.proxy
            .send_clipboard_message(ClipboardMessage::SendFormatData(response));
    }
}
