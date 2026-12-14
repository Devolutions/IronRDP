use std::sync::Arc;

use ironrdp::cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest,
    FormatDataResponse, LockDataId,
};

use super::EventQueues;
use super::ffi::RdpClipboardHandler;
use crate::error::ffi::CallbackError;

#[derive(Debug)]
pub(super) enum ClipboardEvent {
    Ready,
    RequestFormatList,
    FormatListResponse { accepted: bool },
    RemoteCopy(Vec<ClipboardFormat>),
    FormatDataRequest { format_id: u32 },
    FormatDataResponse { is_error: bool, data: Vec<u8> },
}

/// `Send` clipboard backend plugged into `ironrdp_client::rdp::RdpClient`.
///
/// Diplomat .NET traits are strictly `!Send + !Sync`, so every backend callback from the
/// background Tokio thread is queued here and later dispatched synchronously on the .NET
/// thread calling `RdpClientSession::poll_clipboard_events`.
#[derive(Debug)]
pub(super) struct ChannelCliprdrBackend {
    queues: Arc<EventQueues>,
    temporary_directory: String,
}

ironrdp_core::impl_as_any!(ChannelCliprdrBackend);

impl CliprdrBackend for ChannelCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        &self.temporary_directory
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        self.queues.push_clipboard(ClipboardEvent::Ready);
    }

    fn on_request_format_list(&mut self) {
        self.queues.push_clipboard(ClipboardEvent::RequestFormatList);
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.queues
            .push_clipboard(ClipboardEvent::FormatListResponse { accepted: ok });
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.queues
            .push_clipboard(ClipboardEvent::RemoteCopy(available_formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.queues.push_clipboard(ClipboardEvent::FormatDataRequest {
            format_id: request.format.value(),
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.queues.push_clipboard(ClipboardEvent::FormatDataResponse {
            is_error: response.is_error(),
            data: response.data().to_vec(),
        });
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

pub(super) struct ChannelCliprdrBackendFactory {
    queues: Arc<EventQueues>,
}

impl ChannelCliprdrBackendFactory {
    pub(super) fn new(queues: Arc<EventQueues>) -> Self {
        Self { queues }
    }
}

impl CliprdrBackendFactory for ChannelCliprdrBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ChannelCliprdrBackend {
            queues: Arc::clone(&self.queues),
            temporary_directory: String::new(),
        })
    }
}

pub(super) fn dispatch_clipboard_event(
    event: &ClipboardEvent,
    handler: &impl RdpClipboardHandler,
) -> Result<(), CallbackError> {
    match event {
        ClipboardEvent::Ready => handler.on_ready(),
        ClipboardEvent::RequestFormatList => handler.on_request_format_list(),
        ClipboardEvent::FormatListResponse { accepted } => handler.on_format_list_response(*accepted),
        ClipboardEvent::RemoteCopy(formats) => {
            let count = u32::try_from(formats.len()).unwrap_or(u32::MAX);
            handler.on_remote_copy_start(count)?;
            for format in formats {
                let name = format.name().map_or("", |n| n.value());
                handler.on_remote_format(format.id().value(), name)?;
            }
            handler.on_remote_copy_end()
        }
        ClipboardEvent::FormatDataRequest { format_id } => handler.on_format_data_request(*format_id),
        ClipboardEvent::FormatDataResponse { is_error, data } => handler.on_format_data_response(*is_error, data),
    }
}
