//! Client processor for the Printer Ticket Interface (`TSVCTKT`).
//!
//! The server opens one `TSVCTKT` channel per redirected printer and binds it with BIND_PRINTER_REQ,
//! so later requests on the channel refer to that printer ([MS-RDPEXPS 3.2.5.2.1.3]).
//! Register the processor with a factory that creates one handler per channel.
//!
//! [MS-RDPEXPS 3.2.5.2.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

use crate::pdu::ticket::{
    BindPrinterReply, DeviceNamespaceReply, DevmodeReply, SupportedVersionsReply, TicketCall, TicketReply,
    TicketRequest, TicketResponse, XmlReply,
};
use crate::pdu::{DEFAULT_INTERFACE_ID, QueryInterfaceReply};
use crate::{E_NOTIMPL, MAX_MESSAGE_SIZE, TICKET_CHANNEL_NAME};

/// Client printer driver operations behind the Printer Ticket Interface.
///
/// Print tickets and print capabilities are XML documents, and DEVMODEs are the client driver's binary structures.
/// Every method answers one request, and the processor calls it from the session loop, so it must return promptly.
/// The defaults answer `E_NOTIMPL`.
pub trait PrintTicketHandler: Send {
    /// GET_SUPPORTED_VERSIONS_REQ: the print ticket provider versions the driver of `client_printer_id` supports.
    ///
    /// `client_printer_id` is the DeviceId the printer was announced with on the device redirection channel.
    fn get_supported_versions(&mut self, client_printer_id: u32) -> SupportedVersionsReply {
        let _ = client_printer_id;
        SupportedVersionsReply {
            versions: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// BIND_PRINTER_REQ: binds this channel to the driver of `client_printer_id` at a provider `version`.
    fn bind_printer(&mut self, client_printer_id: u32, version: u32) -> BindPrinterReply {
        let _ = (client_printer_id, version);
        BindPrinterReply {
            options: 0,
            devmode_flags: 0,
            namespaces: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// QUERY_DEV_NS_REQ: the driver's private print schema namespace URI.
    fn query_device_namespace(&mut self) -> DeviceNamespaceReply {
        DeviceNamespaceReply {
            default_namespace: None,
            result: E_NOTIMPL,
        }
    }

    /// PRINT_TKT_TO_DEVMODE_REQ: merges `print_ticket` into `devmode`.
    fn print_ticket_to_devmode(&mut self, print_ticket: Vec<u8>, devmode: Vec<u8>) -> DevmodeReply {
        let _ = (print_ticket, devmode);
        DevmodeReply {
            devmode: Vec::new(),
            result: E_NOTIMPL,
        }
    }

    /// DEVMODE_TO_PRINT_TKT_REQ: merges `devmode` into `print_ticket`.
    fn devmode_to_print_ticket(&mut self, devmode: Vec<u8>, print_ticket: Vec<u8>) -> XmlReply {
        let _ = (devmode, print_ticket);
        not_implemented()
    }

    /// PRINT_CAPS_REQ (`print_ticket` is `None`) or PRINT_CAPS_FROM_PRINT_TKT_REQ: the print capabilities document.
    fn print_capabilities(&mut self, print_ticket: Option<Vec<u8>>) -> XmlReply {
        let _ = print_ticket;
        not_implemented()
    }

    /// VALIDATE_PRINT_TKT_REQ: validates `print_ticket` against the driver and returns the corrected ticket.
    fn validate_print_ticket(&mut self, print_ticket: Vec<u8>) -> XmlReply {
        let _ = print_ticket;
        not_implemented()
    }
}

fn not_implemented() -> XmlReply {
    XmlReply {
        document: None,
        result: E_NOTIMPL,
    }
}

/// Client processor for the `TSVCTKT` channel.
///
/// A malformed message or one that names an interface the client never issued violates the protocol, and the
/// specification has the client drop the channel ([MS-RDPEXPS 3.1.5.1]).
/// A processor cannot close its own channel, so it stops answering and reports [`Self::failed`];
/// the embedder closes the channel with `DrdynvcClient::close_channel`.
///
/// [MS-RDPEXPS 3.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
// UNTESTED: registration through `DrdynvcClient::with_dynamic_channel_factory`, with one processor per printer channel.
pub struct PrintTicketClient {
    handler: Box<dyn PrintTicketHandler>,
    state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The server released the default interface, so a message on it fails the channel.
    Released,
    Failed,
}

impl core::fmt::Debug for PrintTicketClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PrintTicketClient")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl PrintTicketClient {
    pub fn new(handler: Box<dyn PrintTicketHandler>) -> Self {
        Self {
            handler,
            state: State::Open,
        }
    }

    /// Returns whether the server violated the protocol, so the channel should be closed.
    pub fn failed(&self) -> bool {
        self.state == State::Failed
    }

    fn fail(&mut self, reason: &'static str) -> Vec<DvcMessage> {
        warn!(reason, "Printer ticket channel failed");
        self.state = State::Failed;
        Vec::new()
    }
}

impl_as_any!(PrintTicketClient);

impl DvcProcessor for PrintTicketClient {
    fn channel_name(&self) -> &str {
        TICKET_CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "Printer ticket channel started");
        self.state = State::Open;
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        match self.state {
            State::Open => {}
            // A message on a released interface fails the channel ([MS-RDPEXPS 3.1.5.2.2.2]).
            State::Released => return Ok(self.fail("message on the released interface")),
            State::Failed => {
                debug!("Ignoring a printer ticket message on a failed channel");
                return Ok(Vec::new());
            }
        }
        let request: TicketRequest = match decode(payload) {
            Ok(request) => request,
            Err(error) => {
                warn!(%error, "Malformed printer ticket message");
                return Ok(self.fail("malformed message"));
            }
        };
        if request.header.interface_id != DEFAULT_INTERFACE_ID {
            return Ok(self.fail("message names an unknown interface"));
        }

        let handler = &mut self.handler;
        let reply = match request.call {
            TicketCall::Release => {
                debug!("Server released the printer ticket interface");
                self.state = State::Released;
                return Ok(Vec::new());
            }
            TicketCall::QueryInterface { .. } => TicketReply::QueryInterface(QueryInterfaceReply::refused()),
            TicketCall::GetSupportedVersions { client_printer_id } => {
                TicketReply::GetSupportedVersions(handler.get_supported_versions(client_printer_id))
            }
            TicketCall::BindPrinter {
                client_printer_id,
                version,
            } => TicketReply::BindPrinter(handler.bind_printer(client_printer_id, version)),
            TicketCall::QueryDeviceNamespace => TicketReply::QueryDeviceNamespace(handler.query_device_namespace()),
            TicketCall::PrintTicketToDevmode { print_ticket, devmode } => {
                TicketReply::PrintTicketToDevmode(handler.print_ticket_to_devmode(print_ticket, devmode))
            }
            TicketCall::DevmodeToPrintTicket { devmode, print_ticket } => {
                TicketReply::DevmodeToPrintTicket(handler.devmode_to_print_ticket(devmode, print_ticket))
            }
            TicketCall::PrintCapabilities => TicketReply::PrintCapabilities(handler.print_capabilities(None)),
            TicketCall::PrintCapabilitiesFromPrintTicket { print_ticket } => {
                TicketReply::PrintCapabilitiesFromPrintTicket(handler.print_capabilities(Some(print_ticket)))
            }
            TicketCall::ValidatePrintTicket { print_ticket } => {
                TicketReply::ValidatePrintTicket(handler.validate_print_ticket(print_ticket))
            }
            TicketCall::Unsupported { function_id } => {
                debug!(function_id, "Unsupported printer ticket function");
                TicketReply::NotSupported
            }
        };
        Ok(vec![Box::new(TicketResponse {
            header: request.header,
            reply,
        })])
    }

    fn close(&mut self, channel_id: u32) {
        debug!(channel_id, "Printer ticket channel closed");
    }
}

impl DvcClientProcessor for PrintTicketClient {}
