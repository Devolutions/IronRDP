//! Client processor for the Printer Driver Interface (`XPSRD`).
//!
//! The server opens one `XPSRD` channel per redirected printer and names the printer with INIT_PRINTER_REQ.
//! Register the processor with a factory that creates one handler per channel.
//!
//! The asynchronous printer and document properties requests open a dialog and return at once.
//! When the dialog closes, the embedder looks the processor up by channel ID and calls
//! [`PrinterDriverClient::complete_printer_properties`] or [`PrinterDriverClient::complete_document_properties`],
//! which call the server callback interface the request carried. Once the server answers, the processor releases that interface.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::pdu::driver::{
    AllDeviceCapabilitiesReply, CallbackCall, CallbackRequest, CallbackResponse, ConvertDevmodeReply,
    ConvertDevmodeRequest, DeviceCapabilityReply, DeviceCapabilityRequest, DocumentPropertiesReply,
    DocumentPropertiesRequest, DriverCall, DriverReply, DriverRequest, DriverResponse, PdevAdjustmentReply,
    PdevAdjustmentRequest, PrinterPropertiesReply, Undocumented0x103Reply,
};
use crate::pdu::{DEFAULT_INTERFACE_ID, InterfaceRelease, MessageHeader, QueryInterfaceReply};
use crate::{DRIVER_CHANNEL_NAME, E_BUSY, E_INVALIDARG, E_NOTIMPL, MAX_MESSAGE_SIZE, S_OK};

/// MessageId of the callback requests and interface releases the client sends, as Windows App sends them.
const CALLBACK_MESSAGE_ID: u32 = 0;

/// Client printer driver operations behind the Printer Driver Interface.
///
/// Every method answers one request, and the processor calls it from the session loop, so it must return promptly.
/// Unless stated otherwise, the defaults answer `E_NOTIMPL`.
pub trait PrinterDriverHandler: Send {
    /// INIT_PRINTER_REQ: opens the driver of `client_printer_id` and returns an HRESULT.
    ///
    /// `client_printer_id` is the DeviceId the printer was announced with on the device redirection channel.
    /// The processor answers capability and dialog requests only after this succeeds.
    fn initialize_printer(&mut self, client_printer_id: u32) -> u32;

    /// GET_ALL_DEV_CAPS_REQ: the outcome of every device capability query, in the driver's order.
    fn all_device_capabilities(&mut self) -> AllDeviceCapabilitiesReply {
        AllDeviceCapabilitiesReply {
            capabilities: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// CONVERT_DEVMODE_REQ: the driver's `DrvConvertDevMode`.
    fn convert_devmode(&mut self, request: ConvertDevmodeRequest) -> ConvertDevmodeReply {
        let _ = request;
        ConvertDevmodeReply {
            output: Vec::new(),
            needed: 0,
            return_value: 0,
            error_code: 0,
            result: E_NOTIMPL,
        }
    }

    /// GET_DEVICE_CAP_REQ: one `DeviceCapabilities` query.
    fn device_capability(&mut self, request: DeviceCapabilityRequest) -> DeviceCapabilityReply {
        let _ = request;
        DeviceCapabilityReply {
            return_value: 0,
            output: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// DOC_PROPERTIES_REQ: the driver's `DocumentProperties`, which shows a modal dialog when `mode` asks for a prompt.
    fn document_properties(&mut self, request: DocumentPropertiesRequest) -> DocumentPropertiesReply {
        let _ = request;
        DocumentPropertiesReply {
            return_value: 0,
            error_code: 0,
            devmode: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// ASYNC_DOC_PROPS_REQ: opens the document properties dialog and returns an HRESULT without waiting for it.
    ///
    /// On success, report the outcome with [`PrinterDriverClient::complete_document_properties`] on `channel_id`.
    fn start_document_properties(&mut self, channel_id: u32, request: DocumentPropertiesRequest) -> u32 {
        let _ = (channel_id, request);
        E_NOTIMPL
    }

    /// ASYNC_PRINTER_PROPS_REQ: opens the printer properties dialog and returns an HRESULT without waiting for it.
    ///
    /// `flags` holds `XPSREDIR_PRINTER_PROPERTIES_FLAGS_NO_PERMISSION` when the printer is to be opened without administrative rights.
    /// On success, report the outcome with [`PrinterDriverClient::complete_printer_properties`] on `channel_id`.
    fn start_printer_properties(&mut self, channel_id: u32, flags: u32, server_window: u64) -> u32 {
        let _ = (channel_id, flags, server_window);
        E_NOTIMPL
    }

    /// FunctionId 0x108: shows the printer properties dialog and answers once it closes.
    fn printer_properties(&mut self, flags: u32, server_window: u64) -> PrinterPropertiesReply {
        let _ = (flags, server_window);
        PrinterPropertiesReply {
            return_value: 0,
            error_code: 0,
            result: E_NOTIMPL,
        }
    }

    /// CANCEL_ASYNC_DOC_PROPS_REQ: closes the document properties dialog, which still completes.
    ///
    /// The default answers `S_OK`, as Windows App always does.
    fn cancel_document_properties(&mut self) -> u32 {
        S_OK
    }

    /// CANCEL_ASYNC_PRINTER_PROPS_REQ: closes the printer properties dialog, which still completes.
    ///
    /// The default answers `S_OK`, as Windows App always does.
    fn cancel_printer_properties(&mut self) -> u32 {
        S_OK
    }

    /// MOVE_DOC_PROPERTIES_REQ: moves the document properties dialog by an offset relative to its owner window.
    ///
    /// The default answers `S_OK`, as Windows App always does.
    fn move_document_properties(&mut self, x: u32, y: u32) -> u32 {
        let _ = (x, y);
        S_OK
    }

    /// MXDC_GETPDEV_ADJUSTMENT_REQ: the driver's adjustment of the printer device properties.
    fn pdev_adjustment(&mut self, request: PdevAdjustmentRequest) -> PdevAdjustmentReply {
        let _ = request;
        PdevAdjustmentReply {
            properties: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// The channel closed; any open dialog will not be reported.
    fn channel_closed(&mut self) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The server released the default interface, so a message on it fails the channel.
    Released,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dialog {
    /// The server callback interface.
    callback: u32,
    /// Whether the callback request was sent and its response is awaited.
    reported: bool,
}

/// Client processor for the `XPSRD` channel.
///
/// A malformed message, a message that names an interface the client does not know, or a capability or dialog request
/// before INIT_PRINTER_REQ violates the protocol, and the specification has the client drop the channel
/// ([MS-RDPEXPS 3.1.5.1], [MS-RDPEXPS 3.2.5.3.1]).
/// A processor cannot close its own channel, so it stops answering and reports [`Self::failed`];
/// the embedder closes the channel with `DrdynvcClient::close_channel`.
///
/// [MS-RDPEXPS 3.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
/// [MS-RDPEXPS 3.2.5.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
// UNTESTED: registration through `DrdynvcClient::with_dynamic_channel_factory`, with one processor per printer channel.
pub struct PrinterDriverClient {
    handler: Box<dyn PrinterDriverHandler>,
    channel_id: Option<u32>,
    state: State,
    initialized: bool,
    printer_dialog: Option<Dialog>,
    document_dialog: Option<Dialog>,
}

impl core::fmt::Debug for PrinterDriverClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PrinterDriverClient")
            .field("channel_id", &self.channel_id)
            .field("state", &self.state)
            .field("initialized", &self.initialized)
            .field("printer_dialog", &self.printer_dialog)
            .field("document_dialog", &self.document_dialog)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    Printer,
    Document,
}

impl PrinterDriverClient {
    pub fn new(handler: Box<dyn PrinterDriverHandler>) -> Self {
        Self {
            handler,
            channel_id: None,
            state: State::Open,
            initialized: false,
            printer_dialog: None,
            document_dialog: None,
        }
    }

    /// Returns whether the server violated the protocol, so the channel should be closed.
    pub fn failed(&self) -> bool {
        self.state == State::Failed
    }

    /// Returns whether an asynchronous printer properties dialog has not been reported yet.
    pub fn printer_properties_pending(&self) -> bool {
        self.printer_dialog.is_some_and(|dialog| !dialog.reported)
    }

    /// Returns whether an asynchronous document properties dialog has not been reported yet.
    pub fn document_properties_pending(&self) -> bool {
        self.document_dialog.is_some_and(|dialog| !dialog.reported)
    }

    /// Returns the callback interfaces whose request the server has not answered yet.
    ///
    /// The specification has the client fail a request unanswered after 60 seconds and close the channel
    /// ([MS-RDPEXPS 3.1.2]); this crate has no clock, so the embedder runs a timer for each interface.
    ///
    /// [MS-RDPEXPS 3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    pub fn callbacks_awaited(&self) -> impl Iterator<Item = u32> + '_ {
        [self.printer_dialog, self.document_dialog]
            .into_iter()
            .flatten()
            .filter(|dialog| dialog.reported)
            .map(|dialog| dialog.callback)
    }

    /// Reports the closed printer properties dialog to the server (PRINTER_PROPS_CALLBACK_REQ).
    ///
    /// `return_value` and `error_code` are those of the driver's `PrinterProperties`.
    pub fn complete_printer_properties(&mut self, return_value: u32, error_code: u32) -> PduResult<Vec<SvcMessage>> {
        self.complete(
            DialogKind::Printer,
            CallbackCall::PrinterProperties {
                return_value,
                error_code,
            },
        )
    }

    /// Reports the closed document properties dialog to the server (DOC_PROPS_CALLBACK_REQ).
    ///
    /// `return_value` and `error_code` are those of the driver's `DocumentProperties`, and `devmode` its output.
    pub fn complete_document_properties(
        &mut self,
        return_value: u32,
        error_code: u32,
        devmode: Vec<u8>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.complete(
            DialogKind::Document,
            CallbackCall::DocumentProperties {
                return_value,
                error_code,
                devmode,
            },
        )
    }

    fn complete(&mut self, kind: DialogKind, call: CallbackCall) -> PduResult<Vec<SvcMessage>> {
        const CONTEXT: &str = "PrinterDriverClient::complete";

        let channel_id = match self.channel_id {
            Some(channel_id) if self.state != State::Failed => channel_id,
            _ => return Err(pdu_other_err!(CONTEXT, "printer driver channel is not open")),
        };
        let dialog = match kind {
            DialogKind::Printer => &mut self.printer_dialog,
            DialogKind::Document => &mut self.document_dialog,
        };
        let Some(dialog) = dialog.as_mut().filter(|dialog| !dialog.reported) else {
            return Err(pdu_other_err!(CONTEXT, "no properties dialog of this kind is pending"));
        };
        let request = CallbackRequest {
            header: MessageHeader::new(dialog.callback, CALLBACK_MESSAGE_ID),
            call,
        };
        let messages = encode_dvc_messages(channel_id, vec![Box::new(request)], ChannelFlags::empty())
            .map_err(|error| encode_err!(error))?;
        dialog.reported = true;
        Ok(messages)
    }

    fn fail(&mut self, reason: &'static str) -> Vec<DvcMessage> {
        warn!(reason, "Printer driver channel failed");
        self.state = State::Failed;
        Vec::new()
    }

    fn dialog_mut(&mut self, kind: DialogKind) -> &mut Option<Dialog> {
        match kind {
            DialogKind::Printer => &mut self.printer_dialog,
            DialogKind::Document => &mut self.document_dialog,
        }
    }

    /// Handles a message on a server callback interface: the response to a callback request.
    fn process_callback_response(&mut self, interface_id: u32, payload: &[u8]) -> Vec<DvcMessage> {
        let kind = [DialogKind::Printer, DialogKind::Document].into_iter().find(|kind| {
            self.dialog_mut(*kind)
                .is_some_and(|dialog| dialog.reported && dialog.callback == interface_id)
        });
        let Some(kind) = kind else {
            return self.fail("message names an unknown interface");
        };
        let response: CallbackResponse = match decode(payload) {
            Ok(response) => response,
            Err(error) => {
                warn!(%error, "Malformed properties callback response");
                return self.fail("malformed message");
            }
        };
        if response.header.message_id != CALLBACK_MESSAGE_ID {
            return self.fail("callback response answers no request");
        }
        debug!(
            ?kind,
            result = response.result,
            "Server acknowledged the properties callback"
        );
        *self.dialog_mut(kind) = None;
        vec![Box::new(InterfaceRelease {
            header: MessageHeader::new(interface_id, CALLBACK_MESSAGE_ID),
        })]
    }

    /// Starts an asynchronous dialog and returns the response, followed by the release of `callback` if it will not be called.
    fn start_dialog(
        &mut self,
        header: MessageHeader,
        kind: DialogKind,
        callback: Option<u32>,
        start: impl FnOnce(&mut dyn PrinterDriverHandler) -> u32,
    ) -> Vec<DvcMessage> {
        let callback = match callback {
            Some(callback) if callback != DEFAULT_INTERFACE_ID => callback,
            // Windows App refuses a NULL callback this way. A callback with the default InterfaceId could not be told
            // apart from requests on the driver interface, so it is refused alike.
            _ => return vec![status(header, E_INVALIDARG)],
        };
        if [self.printer_dialog, self.document_dialog]
            .iter()
            .flatten()
            .any(|dialog| dialog.callback == callback)
        {
            return self.fail("callback interface is already in use");
        }

        let result = if self.dialog_mut(kind).is_some() {
            E_BUSY
        } else {
            start(self.handler.as_mut())
        };
        if succeeded(result) {
            *self.dialog_mut(kind) = Some(Dialog {
                callback,
                reported: false,
            });
            return vec![status(header, result)];
        }
        // The callback will never be called, so it is released at once ([MS-RDPEXPS 3.1.5.2.2.1]).
        vec![
            status(header, result),
            Box::new(InterfaceRelease {
                header: MessageHeader::new(callback, CALLBACK_MESSAGE_ID),
            }),
        ]
    }

    fn process_request(&mut self, channel_id: u32, request: DriverRequest) -> Vec<DvcMessage> {
        let header = request.header;
        let requires_initialization = !matches!(
            request.call,
            DriverCall::Release
                | DriverCall::QueryInterface { .. }
                | DriverCall::InitializePrinter { .. }
                | DriverCall::Unsupported { .. }
        );
        if requires_initialization && !self.initialized {
            return self.fail("request before INIT_PRINTER_REQ");
        }

        let handler = &mut self.handler;
        let reply = match request.call {
            DriverCall::Release => {
                debug!("Server released the printer driver interface");
                self.state = State::Released;
                return Vec::new();
            }
            DriverCall::QueryInterface { .. } => DriverReply::QueryInterface(QueryInterfaceReply::refused()),
            DriverCall::InitializePrinter { client_printer_id } => {
                let result = handler.initialize_printer(client_printer_id);
                self.initialized |= succeeded(result);
                DriverReply::Status { result }
            }
            DriverCall::GetAllDeviceCapabilities => {
                DriverReply::AllDeviceCapabilities(handler.all_device_capabilities())
            }
            DriverCall::ConvertDevmode(request) => DriverReply::ConvertDevmode(handler.convert_devmode(request)),
            // Windows App implements this FunctionId as a stub that returns no data.
            DriverCall::Undocumented0x103 => DriverReply::Undocumented0x103(Undocumented0x103Reply {
                data: Vec::new(),
                result: E_NOTIMPL,
            }),
            DriverCall::GetDeviceCapability(request) => {
                DriverReply::DeviceCapability(handler.device_capability(request))
            }
            DriverCall::DocumentProperties(request) => {
                DriverReply::DocumentProperties(handler.document_properties(request))
            }
            DriverCall::AsyncDocumentProperties { request, callback } => {
                return self.start_dialog(header, DialogKind::Document, callback, |handler| {
                    handler.start_document_properties(channel_id, request)
                });
            }
            DriverCall::AsyncPrinterProperties {
                flags,
                server_window,
                callback,
            } => {
                return self.start_dialog(header, DialogKind::Printer, callback, |handler| {
                    handler.start_printer_properties(channel_id, flags, server_window)
                });
            }
            DriverCall::PrinterProperties { flags, server_window } => {
                DriverReply::PrinterProperties(handler.printer_properties(flags, server_window))
            }
            DriverCall::CancelAsyncDocumentProperties => DriverReply::Status {
                result: handler.cancel_document_properties(),
            },
            DriverCall::CancelAsyncPrinterProperties => DriverReply::Status {
                result: handler.cancel_printer_properties(),
            },
            DriverCall::MoveDocumentProperties { x, y } => DriverReply::Status {
                result: handler.move_document_properties(x, y),
            },
            DriverCall::GetPdevAdjustment(request) => DriverReply::PdevAdjustment(handler.pdev_adjustment(request)),
            DriverCall::Unsupported { function_id } => {
                debug!(function_id, "Unsupported printer driver function");
                DriverReply::NotSupported
            }
        };
        vec![Box::new(DriverResponse { header, reply })]
    }
}

fn status(header: MessageHeader, result: u32) -> DvcMessage {
    Box::new(DriverResponse {
        header,
        reply: DriverReply::Status { result },
    })
}

fn succeeded(result: u32) -> bool {
    result & 0x8000_0000 == 0
}

impl_as_any!(PrinterDriverClient);

impl DvcProcessor for PrinterDriverClient {
    fn channel_name(&self) -> &str {
        DRIVER_CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "Printer driver channel started");
        self.channel_id = Some(channel_id);
        self.state = State::Open;
        self.initialized = false;
        self.printer_dialog = None;
        self.document_dialog = None;
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if self.state == State::Failed {
            debug!("Ignoring a printer driver message on a failed channel");
            return Ok(Vec::new());
        }
        let interface_id = match MessageHeader::peek_interface_id(payload) {
            Ok(interface_id) => interface_id,
            Err(error) => {
                warn!(%error, "Malformed printer driver message");
                return Ok(self.fail("malformed message"));
            }
        };
        if interface_id != DEFAULT_INTERFACE_ID {
            return Ok(self.process_callback_response(interface_id, payload));
        }
        if self.state == State::Released {
            // Only the default interface was released; the callbacks stay valid ([MS-RDPEXPS 3.1.5.2.2.2]).
            return Ok(self.fail("message on the released default interface"));
        }
        match decode::<DriverRequest>(payload) {
            Ok(request) => Ok(self.process_request(channel_id, request)),
            Err(error) => {
                warn!(%error, "Malformed printer driver message");
                Ok(self.fail("malformed message"))
            }
        }
    }

    fn close(&mut self, channel_id: u32) {
        debug!(channel_id, "Printer driver channel closed");
        self.channel_id = None;
        self.printer_dialog = None;
        self.document_dialog = None;
        self.handler.channel_closed();
    }
}

impl DvcClientProcessor for PrinterDriverClient {}
