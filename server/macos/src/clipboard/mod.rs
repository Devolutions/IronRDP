//! Connection-scoped redirection for the console pasteboard.

mod formats;

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_cliprdr_native::MacClipboard;
use ironrdp_core::impl_as_any;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL};
use objc2_foundation::NSString;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use self::formats::{Format, Item};
use crate::config::Config;
use crate::native;

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
// Leave room to reject large copies without failing channel reassembly and disconnecting the desktop.
pub(crate) const MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;
const RICH_MESSAGE_SIZE: usize = 20 * 1024 * 1024;
const MAX_REMOTE_FILES: usize = 1000;
const MAX_FILE_WRITES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Content {
    None,
    Text,
    Rich,
}

pub(crate) struct Factory {
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    content: Content,
    files: bool,
}

impl Factory {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            sender: None,
            content: if config.clipboard_rich {
                Content::Rich
            } else if config.clipboard_text {
                Content::Text
            } else {
                Content::None
            },
            files: config.clipboard_files,
        }
    }

    pub(crate) fn max_message_size(&self) -> usize {
        if self.content == Content::Rich {
            RICH_MESSAGE_SIZE
        } else {
            MAX_MESSAGE_SIZE
        }
    }
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.sender = Some(sender);
    }
}

impl CliprdrServerFactory for Factory {}

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let mut backend = Backend::new(
            self.sender
                .clone()
                .expect("server installs the event sender before connecting"),
            &NSPasteboard::generalPasteboard(),
            native::console_active,
            self.content,
        );
        if self.files && native::console_active() {
            backend.enable_files();
        }
        Box::new(backend)
    }
}

#[derive(Debug, Default)]
struct Local {
    seen: isize,
    offered: Vec<ClipboardFormat>,
    files: Files,
}

#[derive(Debug, Default)]
enum Files {
    #[default]
    Idle,
    Reset,
    Offered,
    Incoming(Vec<FileDescriptor>, Option<u32>),
    Published,
}

#[derive(Debug)]
struct Channel {
    tx: mpsc::UnboundedSender<ServerEvent>,
    name: String,
    active: fn() -> bool,
    content: Content,
    local: Mutex<Local>,
    ready: AtomicBool,
}

#[derive(Debug)]
struct FileProxy {
    channel: Weak<Channel>,
    writes: RefCell<Vec<oneshot::Receiver<()>>>,
}

impl ClipboardMessageProxy for FileProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let Some(channel) = self.channel.upgrade() else { return };
        if !(channel.active)() {
            return;
        }
        if let ClipboardMessage::SendFileContentsResponse(response) = &message {
            // Allow pipelined reads without queuing an entire file behind a slow client.
            let mut writes = self.writes.borrow_mut();
            writes.retain_mut(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
            if MAX_FILE_WRITES <= writes.len() {
                drop(channel.send(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_error(response.stream_id()),
                )));
            } else {
                writes.push(channel.send(message));
            }
        } else {
            drop(channel.send(message));
        }
    }
}

impl Channel {
    fn board(&self) -> Retained<NSPasteboard> {
        NSPasteboard::pasteboardWithName(&NSString::from_str(&self.name))
    }

    fn send(self: &Arc<Self>, message: ClipboardMessage) -> oneshot::Receiver<()> {
        let (completion, rx) = oneshot::channel();
        let channel = Arc::downgrade(self);
        // A delayed file request must never address an index in a replacement list.
        let file_offer = matches!(message, ClipboardMessage::SendInitiateFileCopy(_));
        let files = file_offer || matches!(message, ClipboardMessage::SendFileContentsRequest(_));
        let count = files.then(|| self.board().changeCount());
        let event = ServerEvent::ClipboardWithValidity {
            message,
            completion,
            is_current: Box::new(move || {
                let Some(channel) = channel.upgrade().filter(|channel| (channel.active)()) else {
                    return false;
                };
                let Some(count) = count else { return true };
                let local = channel.local.lock().expect("pasteboard lock poisoned");
                local.seen == count
                    && channel.board().changeCount() == count
                    && matches!(
                        (&local.files, file_offer),
                        (Files::Offered, true) | (Files::Published, false)
                    )
            }),
        };
        if self.tx.send(event).is_err() {
            warn!("Clipboard event receiver closed");
        }
        rx
    }

    fn poll(self: &Arc<Self>, files: Option<&mut MacClipboard>) -> Option<oneshot::Receiver<()>> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        let board = self.board();
        let mut local = self.local.lock().expect("pasteboard lock poisoned");
        let count = board.changeCount();
        if count == local.seen {
            if let Some(files) = files {
                match &mut local.files {
                    Files::Reset => {
                        files.clear_file_offer();
                        local.files = Files::Idle;
                    }
                    Files::Incoming(list, lock) => {
                        let published = files.publish_files(core::mem::take(list), *lock, count);
                        local.files = Files::Idle;
                        if let Some(seen) = published {
                            local.seen = seen;
                            local.files = Files::Published;
                        }
                    }
                    _ => {}
                }
            }
            return None;
        }
        let invalidate_files = matches!(local.files, Files::Offered);
        *local = Local {
            seen: count,
            ..Local::default()
        };
        if let Some(files) = files {
            files.clear_file_offer();
            // SAFETY: This is the immutable AppKit file URL type.
            let url = unsafe { NSPasteboardTypeFileURL };
            if board.types().is_some_and(|types| types.containsObject(url)) && files.offer_files() {
                local.files = Files::Offered;
                return None;
            }
        }
        if self.content == Content::None && !invalidate_files {
            return None;
        }
        local.offered = formats::local_formats(&board, self.content);
        Some(self.send(ClipboardMessage::SendInitiateCopy(local.offered.clone())))
    }

    fn read(&self, format: ClipboardFormatId) -> Option<OwnedFormatDataResponse> {
        let board = self.board();
        let local = self.local.lock().expect("pasteboard lock poisoned");
        if !local.offered.iter().any(|offered| offered.id() == format) || local.seen != board.changeCount() {
            return None;
        }
        let data = formats::read(&board, format)?;
        (local.seen == board.changeCount()).then_some(data)
    }
}

#[derive(Debug, Default)]
enum Paste {
    #[default]
    Idle,
    Requested(Offer),
    // Format data replies have no ID, so drain the old reply before requesting the latest offer.
    Superseded(Offer),
}

#[derive(Debug)]
struct Offer {
    count: isize,
    requests: VecDeque<(Format, ClipboardFormatId)>,
    item: Item,
}

#[derive(Debug)]
struct Backend {
    channel: Arc<Channel>,
    poller: Option<tokio::task::JoinHandle<()>>,
    files: Option<Box<dyn CliprdrBackend>>,
    negotiated_files: bool,
    paste: Paste,
    writing: Option<oneshot::Receiver<()>>,
    #[cfg(test)]
    received: Option<mpsc::UnboundedSender<usize>>,
}

impl_as_any!(Backend);

impl Backend {
    fn new(
        tx: mpsc::UnboundedSender<ServerEvent>,
        board: &NSPasteboard,
        active: fn() -> bool,
        content: Content,
    ) -> Self {
        Self {
            channel: Arc::new(Channel {
                tx,
                name: board.name().to_string(),
                active,
                content,
                local: Mutex::default(),
                ready: AtomicBool::new(false),
            }),
            poller: None,
            files: None,
            negotiated_files: false,
            paste: Paste::Idle,
            writing: None,
            #[cfg(test)]
            received: None,
        }
    }

    fn enable_files(&mut self) {
        let weak = Arc::downgrade(&self.channel);
        let mut files = match MacClipboard::new(FileProxy {
            channel: Weak::clone(&weak),
            writes: RefCell::default(),
        }) {
            Ok(files) => files,
            Err(error) => {
                warn!(%error, "Could not initialize file clipboard");
                return;
            }
        };
        self.files = Some(files.backend_factory().build_cliprdr_backend());
        // UNTESTED: The server runs this LocalSet on the main thread to poll and drop AppKit presenters.
        // Verify coordinated Finder reads and cleanup on disconnect if the runtime changes.
        self.poller = Some(tokio::task::spawn_local(async move {
            loop {
                let Some(channel) = weak.upgrade() else { break };
                if !(channel.active)() {
                    break;
                }
                let sent = autoreleasepool(|_| {
                    files.poll();
                    channel.poll(Some(&mut files))
                });
                drop(channel);
                if let Some(sent) = sent
                    && sent.await.is_err()
                {
                    break;
                }
                let delay = if files.needs_poll() { 10 } else { 100 };
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }));
    }

    fn request(&mut self, offer: Offer) {
        if let Some(&(_, id)) = offer.requests.front() {
            self.paste = Paste::Requested(offer);
            drop(self.channel.send(ClipboardMessage::SendInitiatePaste(id)));
        }
    }

    fn response(&mut self) -> Option<Offer> {
        if !(self.channel.active)() {
            return None;
        }
        let count = self.channel.board().changeCount();
        match core::mem::take(&mut self.paste) {
            Paste::Requested(offer) if offer.count == count => Some(offer),
            Paste::Superseded(next) if next.count == count => {
                self.request(next);
                None
            }
            _ => None,
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(poller) = self.poller.take() {
            poller.abort();
        }
    }
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        self.files.as_ref().map_or("", |files| files.temporary_directory())
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        self.files
            .as_ref()
            .map_or_else(ClipboardGeneralCapabilityFlags::empty, |files| {
                files.client_capabilities()
            })
    }

    fn on_ready(&mut self) {
        if self.channel.ready.load(Ordering::Acquire) || !(self.channel.active)() {
            return;
        }
        // Never advertise content copied before this connection.
        self.channel.local.lock().expect("pasteboard lock poisoned").seen = self.channel.board().changeCount();
        self.channel.ready.store(true, Ordering::Release);
        if self.poller.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.channel);
        self.poller = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(channel) = weak.upgrade() else { return };
                if !(channel.active)() {
                    return;
                }
                let sent = autoreleasepool(|_| channel.poll(None));
                drop(channel);
                if let Some(sent) = sent
                    && sent.await.is_err()
                {
                    return;
                }
            }
        }));
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        if let Some(files) = &mut self.files {
            self.negotiated_files = capabilities.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
            files.on_process_negotiated_capabilities(capabilities);
        }
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if !self.channel.ready.load(Ordering::Acquire) || !(self.channel.active)() {
            return;
        }
        let board = self.channel.board();
        let mut local = self.channel.local.lock().expect("pasteboard lock poisoned");
        if matches!(local.files, Files::Published) && local.seen == board.changeCount() {
            board.clearContents();
        }
        let count = board.changeCount();
        *local = Local {
            seen: count,
            files: Files::Reset,
            ..Local::default()
        };
        drop(local);
        let offer = Offer {
            count,
            requests: formats::requests(available_formats, self.channel.content, self.negotiated_files),
            item: Item::default(),
        };
        if matches!(self.paste, Paste::Idle) {
            self.request(offer);
        } else {
            self.paste = Paste::Superseded(offer);
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let busy = self
            .writing
            .as_mut()
            .is_some_and(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let data = if !busy && (self.channel.active)() {
            self.channel.read(request.format)
        } else {
            None
        };
        let sent = self.channel.send(ClipboardMessage::SendFormatData(
            data.unwrap_or_else(FormatDataResponse::new_error),
        ));
        if !busy {
            self.writing = Some(sent);
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some(mut offer) = self.response() else { return };
        #[cfg(test)]
        if let Some(received) = &self.received {
            received.send(response.data().len()).unwrap();
        }
        let (format, _) = offer.requests.pop_front().expect("a request is pending");
        offer.item.accept(format, response);
        if offer.item.png.is_some() {
            offer.requests.retain(|(format, _)| *format != Format::Dib);
        }
        if !offer.requests.is_empty() {
            return self.request(offer);
        }
        let mut local = self.channel.local.lock().expect("pasteboard lock poisoned");
        if let Some(count) = offer
            .item
            .publish(&self.channel.board(), offer.count, self.channel.active)
        {
            local.seen = count;
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if self.negotiated_files
            && let Some(offer) = self.response()
            && matches!(offer.requests.front(), Some((Format::Files, _)))
            && files.len() <= MAX_REMOTE_FILES
        {
            self.channel.local.lock().expect("pasteboard lock poisoned").files =
                Files::Incoming(files.to_vec(), clip_data_id);
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        if self.negotiated_files
            && (self.channel.active)()
            && let Some(files) = &mut self.files
        {
            let local = self.channel.local.lock().expect("pasteboard lock poisoned");
            if request.data_id.is_some()
                || (matches!(local.files, Files::Offered) && local.seen == self.channel.board().changeCount())
            {
                files.on_file_contents_request(request);
                return;
            }
        }
        drop(self.channel.send(ClipboardMessage::SendFileContentsResponse(
            FileContentsResponse::new_error(request.stream_id),
        )));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(files) = &mut self.files
            && self.negotiated_files
            && (self.channel.active)()
        {
            files.on_file_contents_response(response);
        }
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        if let Some(files) = &mut self.files
            && self.negotiated_files
            && (self.channel.active)()
        {
            files.on_lock(data_id);
        }
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        if let Some(files) = &mut self.files {
            files.on_unlock(data_id);
        }
    }

    fn now_ms(&self) -> u64 {
        ironrdp_cliprdr_native::native_now_ms()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use ironrdp_cliprdr::pdu::ClipboardFormatName;
    use objc2_app_kit::{NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeRTF, NSPasteboardTypeString};
    use objc2_foundation::NSData;

    use super::*;

    pub(crate) struct Board(Retained<NSPasteboard>);

    impl Drop for Board {
        fn drop(&mut self) {
            // SAFETY: Only this test owns the uniquely named pasteboard.
            unsafe { objc2::msg_send![&*self.0, releaseGlobally] }
        }
    }

    impl Board {
        pub(crate) fn new() -> Self {
            Self(NSPasteboard::pasteboardWithUniqueName())
        }

        pub(crate) fn factory(&self, received: mpsc::UnboundedSender<usize>) -> Box<dyn CliprdrServerFactory> {
            Box::new(TestFactory {
                name: self.0.name().to_string(),
                sender: None,
                received,
            })
        }

        pub(crate) fn write(&self, value: &str) {
            self.0.clearContents();
            // SAFETY: This is the immutable AppKit plain-text type.
            let format = unsafe { NSPasteboardTypeString };
            assert!(self.0.setString_forType(&NSString::from_str(value), format));
        }

        pub(crate) fn read(&self) -> String {
            // SAFETY: This is the immutable AppKit plain-text type.
            self.0
                .stringForType(unsafe { NSPasteboardTypeString })
                .unwrap()
                .to_string()
        }
    }

    struct TestFactory {
        name: String,
        sender: Option<mpsc::UnboundedSender<ServerEvent>>,
        received: mpsc::UnboundedSender<usize>,
    }

    impl ServerEventSender for TestFactory {
        fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
            self.sender = Some(sender);
        }
    }

    impl CliprdrServerFactory for TestFactory {}

    impl CliprdrBackendFactory for TestFactory {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            let board = NSPasteboard::pasteboardWithName(&NSString::from_str(&self.name));
            let mut backend = Backend::new(self.sender.clone().unwrap(), &board, || true, Content::Text);
            backend.received = Some(self.received.clone());
            Box::new(backend)
        }
    }

    fn next_message(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) -> ClipboardMessage {
        let ServerEvent::ClipboardWithValidity {
            message, completion, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a connection-scoped clipboard event");
        };
        let _ = completion.send(());
        message
    }

    // oracle: mutant writing a rich format separately replaces the plain fallback or echoes the remote copy
    #[tokio::test]
    async fn rich_offer_uses_peer_ids_and_publishes_one_item() {
        let board = Board::new();
        board.write("before");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Rich);
        backend.on_ready();
        let html = ClipboardFormatId(0xd132);
        let rtf = ClipboardFormatId(0xd133);
        backend.on_remote_copy(&[
            ClipboardFormat::new(html).with_name(ClipboardFormatName::HTML),
            ClipboardFormat::new(rtf).with_name(ClipboardFormatName::new("Rich Text Format")),
            ClipboardFormat::new(TEXT),
        ]);
        for _ in 0..3 {
            assert_eq!(board.read(), "before");
            let ClipboardMessage::SendInitiatePaste(id) = next_message(&mut rx) else {
                panic!("missing format request");
            };
            let response = if id == html {
                FormatDataResponse::new_data(
                    ironrdp_cliprdr_format::html::plain_html_to_cf_html("<b>A</b>").into_bytes(),
                )
            } else if id == rtf {
                FormatDataResponse::new_data(b"{\\rtf1 A}\0".as_slice())
            } else {
                assert_eq!(id, TEXT);
                FormatDataResponse::new_unicode_string("A")
            };
            backend.on_format_data_response(response);
        }
        assert_eq!(board.0.pasteboardItems().unwrap().count(), 1);
        assert_eq!(board.read(), "A");
        // SAFETY: These are immutable AppKit pasteboard type constants.
        let (html, rtf) = unsafe { (NSPasteboardTypeHTML, NSPasteboardTypeRTF) };
        assert_eq!(board.0.dataForType(html).unwrap().to_vec(), b"<b>A</b>");
        assert_eq!(board.0.dataForType(rtf).unwrap().to_vec(), b"{\\rtf1 A}");
        assert!(backend.channel.poll(None).is_none());
    }

    // oracle: mutant a failed rich representation loses valid text, or the next local offer uses peer IDs
    #[tokio::test]
    async fn malformed_html_preserves_text_and_local_formats_are_rendered_by_name() {
        let board = Board::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Rich);
        backend.on_ready();
        let html_id = ClipboardFormatId(0xd312);
        backend.on_remote_copy(&[
            ClipboardFormat::new(TEXT),
            ClipboardFormat::new(html_id).with_name(ClipboardFormatName::HTML),
        ]);
        for _ in 0..2 {
            let ClipboardMessage::SendInitiatePaste(id) = next_message(&mut rx) else {
                panic!("expected text or HTML request");
            };
            backend.on_format_data_response(if id == TEXT {
                FormatDataResponse::new_unicode_string("fallback")
            } else {
                FormatDataResponse::new_data(b"bad HTML header".as_slice())
            });
        }
        assert_eq!(board.read(), "fallback");
        board.write("local");
        // SAFETY: These are immutable AppKit pasteboard type constants.
        let (html, rtf) = unsafe { (NSPasteboardTypeHTML, NSPasteboardTypeRTF) };
        assert!(
            board
                .0
                .setData_forType(Some(&NSData::with_bytes(b"<i>local</i>")), html)
        );
        assert!(
            board
                .0
                .setData_forType(Some(&NSData::with_bytes(b"{\\rtf1 local}")), rtf)
        );
        drop(backend.channel.poll(None));
        let ClipboardMessage::SendInitiateCopy(formats) = next_message(&mut rx) else {
            panic!("expected a local offer");
        };
        let mut read = |name: &str| {
            let format = formats
                .iter()
                .find(|f| f.name().is_some_and(|n| n.value() == name))
                .unwrap()
                .id();
            backend.on_format_data_request(FormatDataRequest { format });
            let ClipboardMessage::SendFormatData(data) = next_message(&mut rx) else {
                panic!("expected clipboard data");
            };
            data
        };
        assert_eq!(
            ironrdp_cliprdr_format::html::cf_html_to_plain_html(read("HTML Format").data()).unwrap(),
            "<i>local</i>"
        );
        assert_eq!(read("Rich Text Format").data(), b"{\\rtf1 local}\0");
    }

    // oracle: property round-trip
    // oracle: mutant a 2560×1440 screen copy exceeds the channel limit or a failed DIBV5 prevents DIB fallback
    #[tokio::test]
    async fn screenshot_falls_back_to_dib_and_survives_the_round_trip() {
        let board = Board::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Rich);
        backend.on_ready();
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 2560, 1440);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[255, 0, 17].repeat(2560 * 1440))
            .unwrap();
        board.0.clearContents();
        // SAFETY: This is the immutable AppKit PNG type.
        let image = unsafe { NSPasteboardTypePNG };
        assert!(board.0.setData_forType(Some(&NSData::with_bytes(&png)), image));
        drop(backend.channel.poll(None));
        let ClipboardMessage::SendInitiateCopy(formats) = next_message(&mut rx) else {
            panic!("expected an image offer");
        };
        let dib = ClipboardFormatId::CF_DIB;
        let v5 = ClipboardFormatId::CF_DIBV5;
        assert!(formats.contains(&ClipboardFormat::new(dib)));
        assert!(formats.contains(&ClipboardFormat::new(v5)));
        backend.on_format_data_request(FormatDataRequest { format: dib });
        let ClipboardMessage::SendFormatData(data) = next_message(&mut rx) else {
            panic!("expected a bitmap");
        };
        assert!(!data.is_error());
        assert!(data.data().len() + 8 <= RICH_MESSAGE_SIZE);
        board.write("waiting");
        backend.on_remote_copy(&formats);
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendInitiatePaste(id) if id == v5));
        backend.on_format_data_response(FormatDataResponse::new_error());
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendInitiatePaste(id) if id == dib));
        assert_eq!(board.read(), "waiting");
        backend.on_format_data_response(data);
        let bytes = board.0.dataForType(image).unwrap().to_vec();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (2560, 1440));
        assert_eq!(&pixels[..3], &[255, 0, 17]);
        assert!(backend.channel.poll(None).is_none());
    }

    // oracle: mutant a delayed file read addresses a different file at the same index after a new copy
    #[tokio::test]
    async fn a_new_copy_invalidates_a_queued_file_read() {
        let board = Board::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::None);
        backend.on_ready();
        backend.channel.local.lock().unwrap().files = Files::Published;
        let proxy = FileProxy {
            channel: Arc::downgrade(&backend.channel),
            writes: RefCell::default(),
        };
        proxy.send_clipboard_message(ClipboardMessage::SendFileContentsRequest(FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: ironrdp_cliprdr::pdu::FileContentsFlags::RANGE,
            position: 0,
            requested_size: 1,
            data_id: None,
        }));
        let ServerEvent::ClipboardWithValidity { is_current, .. } = rx.try_recv().unwrap() else {
            panic!("expected a file request");
        };
        assert!(is_current());
        board.write("new");
        assert!(!is_current());
        backend.on_remote_copy(&[]);
        assert_eq!(board.read(), "new");
    }

    // oracle: mutant a stale file list overwrites a newer copy, or files-only mode redirects text
    #[tokio::test]
    async fn file_requests_require_negotiation_and_drain_superseded_replies() {
        let board = Board::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::None);
        backend.files = Some(Box::new(ironrdp_cliprdr_native::StubCliprdrBackend::new()));
        let id = ClipboardFormatId(0xd234);
        let formats = [
            ClipboardFormat::new(TEXT),
            ClipboardFormat::new(id).with_name(ClipboardFormatName::FILE_LIST),
        ];
        board.write("private");
        assert!(backend.channel.poll(None).is_none());
        backend.on_ready();
        backend.on_remote_copy(&formats);
        assert!(rx.try_recv().is_err());
        backend.on_process_negotiated_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
        backend.on_remote_copy(&formats);
        backend.on_remote_copy(&formats);
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendInitiatePaste(format) if format == id));
        assert!(rx.try_recv().is_err());
        backend.on_remote_file_list(&[FileDescriptor::new("old")], Some(41));
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendInitiatePaste(format) if format == id));
        board.write("local wins");
        backend.on_remote_file_list(&[FileDescriptor::new("late")], Some(42));
        drop(backend.channel.poll(None));
        assert!(rx.try_recv().is_err());
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendFormatData(data) if data.is_error()));
        assert_eq!(board.read(), "local wins");
    }

    // oracle: mutant a Finder file URL exposes its accompanying name or preview without file sharing
    #[tokio::test]
    async fn rich_mode_does_not_share_files_or_their_alternate_formats() {
        let board = Board::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Rich);
        backend.on_ready();
        assert!(backend.client_capabilities().is_empty());
        board.write("name");
        // SAFETY: This is an immutable AppKit pasteboard type.
        let url = unsafe { NSPasteboardTypeFileURL };
        assert!(board.0.setString_forType(&NSString::from_str("file:///example"), url));
        drop(backend.channel.poll(None));
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendInitiateCopy(list) if list.is_empty()));
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        assert!(matches!(next_message(&mut rx), ClipboardMessage::SendFormatData(data) if data.is_error()));
        backend.on_remote_copy(&[
            ClipboardFormat::new(ClipboardFormatId(0xc123)).with_name(ClipboardFormatName::FILE_LIST)
        ]);
        assert!(rx.try_recv().is_err());
    }

    // oracle: reference a disposable AppKit pasteboard and CF_UNICODETEXT with CRLF and a UTF-16 terminator
    #[tokio::test]
    async fn only_new_text_is_offered_and_disconnect_invalidates_queued_data() {
        let board = Board::new();
        board.write("before");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Text);
        backend.on_ready();
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendFormatData(data),
            completion,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("missing response")
        };
        assert!(data.is_error());
        completion.send(()).unwrap();
        board.write("A\n\u{1f422}");
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendInitiateCopy(formats),
            completion,
            ..
        } = event
        else {
            panic!("missing offer")
        };
        assert_eq!(formats, [ClipboardFormat::new(TEXT)]);
        completion.send(()).unwrap();
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendFormatData(data),
            is_current,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("missing text")
        };
        assert_eq!(data.data(), b"A\0\r\0\n\0\x3d\xd8\x22\xdc\0\0");
        assert!(is_current());
        drop(backend);
        assert!(!is_current());
    }

    // oracle: mutant an old reply overwrites a newer remote offer or a local copy
    #[tokio::test]
    async fn latest_copy_wins_without_echoing_remote_text() {
        let board = Board::new();
        board.write("initial");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Text);
        backend.on_ready();
        let text = [ClipboardFormat::new(TEXT)];
        backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_DIB)]);
        assert!(rx.try_recv().is_err());
        backend.on_remote_copy(&text);
        backend.on_remote_copy(&text);
        assert_eq!(rx.len(), 1);
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("old"));
        assert_eq!(board.read(), "initial");
        assert_eq!(rx.len(), 2);
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("new\r\n\u{1f422}"));
        assert_eq!(board.read(), "new\n\u{1f422}");
        assert!(backend.channel.poll(None).is_none());
        backend.on_remote_copy(&text);
        board.write("local");
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("late"));
        assert_eq!(board.read(), "local");
    }

    // oracle: mutant malformed clipboard data clears a valid local copy
    #[tokio::test]
    async fn invalid_text_leaves_the_pasteboard_untouched() {
        let board = Board::new();
        board.write("preserve");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true, Content::Text);
        backend.on_ready();
        for data in [
            vec![65, 0],
            vec![65, 0, 0],
            vec![0, 0xd8, 0, 0],
            vec![0, 0, 65, 0, 0, 0],
        ] {
            backend.on_remote_copy(&[ClipboardFormat::new(TEXT)]);
            backend.on_format_data_response(FormatDataResponse::new_data(data));
            assert_eq!(board.read(), "preserve");
        }
    }

    // oracle: mutant a copy just over the text limit tears down the session or blocks the next paste
    #[tokio::test]
    async fn oversized_copy_does_not_block_the_next_paste() {
        use ironrdp_cliprdr::CliprdrServer;
        use ironrdp_cliprdr::pdu::{ClipboardPdu, FormatList};
        use ironrdp_core::encode_vec;
        use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
        use ironrdp_svc::{StaticChannelSet, StaticVirtualChannel};

        fn receive(channel: &mut StaticVirtualChannel, pdu: ClipboardPdu<'_>) {
            let payload = encode_vec(&pdu).unwrap();
            let mut chunks = payload.chunks(1600).peekable();
            let mut flags = ChannelControlFlags::FLAG_FIRST;
            while let Some(chunk) = chunks.next() {
                if chunks.peek().is_none() {
                    flags |= ChannelControlFlags::FLAG_LAST;
                }
                let mut wire = encode_vec(&ChannelPduHeader {
                    length: u32::try_from(payload.len()).unwrap(),
                    flags,
                })
                .unwrap();
                wire.extend_from_slice(chunk);
                channel.process(&wire).unwrap();
                flags = ChannelControlFlags::empty();
            }
        }

        let board = Board::new();
        board.write("preserve");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut channels = StaticChannelSet::new();
        channels.set_max_message_size(MAX_MESSAGE_SIZE);
        channels.insert(CliprdrServer::new(Box::new(Backend::new(
            tx,
            &board.0,
            || true,
            Content::Text,
        ))));
        let channel = channels.get_by_type_mut::<CliprdrServer>().unwrap();
        channel.start().unwrap();
        for (response, expected) in [
            (FormatDataResponse::new_unicode_string(&"A".repeat(524_288)), "preserve"),
            (FormatDataResponse::new_data(b"B\0\0\0\0\0".as_slice()), "B"),
        ] {
            let offer = FormatList::new_unicode(&[ClipboardFormat::new(TEXT)], true).unwrap();
            receive(channel, ClipboardPdu::FormatList(offer));
            let ServerEvent::ClipboardWithValidity {
                message: ClipboardMessage::SendInitiatePaste(format),
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected text request")
            };
            channel
                .channel_processor_downcast_mut::<CliprdrServer>()
                .unwrap()
                .initiate_paste(format)
                .unwrap();
            receive(channel, ClipboardPdu::FormatDataResponse(response));
            assert_eq!(board.read(), expected);
        }
    }
}
