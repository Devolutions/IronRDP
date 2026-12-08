//! Easy Print ([MS-RDPEXPS]) for the redirected printers.
//!
//! The printers are announced on the device redirection channel in XPS mode, and the server's Easy Print driver opens one
//! `TSVCTKT` and one `XPSRD` channel per printer, naming it by the DeviceId it was announced with. The handlers of
//! `ironrdp-rdpdr-native` resolve that ID to the local queue through a table this module fills when the device
//! redirection channel is built.
//!
//! [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use std::sync::Arc;

use ironrdp_dvc::{DrdynvcClient, DvcMessageBatch};
use ironrdp_rdpdr::backend::RdpdrPrinter;
use ironrdp_rdpdr_native::easy_print::{
    EasyPrintPrinters, PropertiesDialogOutcome, WindowsPrintTicketHandler, WindowsPrinterDriverHandler,
};
use ironrdp_rdpexps::driver::PrinterDriverClient;
use ironrdp_rdpexps::ticket::{PrintTicketClient, PrintTicketHandler};
use ironrdp_rdpexps::{DRIVER_CHANNEL_NAME, TICKET_CHANNEL_NAME};
use ironrdp_session::ActiveStage;
use tracing::{debug, warn};

use crate::rdp::{RdpInputEvent, RdpInputSender};

/// The Easy Print channels of one connection and the printers they serve.
#[derive(Debug, Clone)]
pub(crate) struct EasyPrint {
    printers: EasyPrintPrinters,
}

impl EasyPrint {
    /// Registers the `TSVCTKT` and `XPSRD` channels, which open once per redirected printer.
    // UNTESTED: a server opens one pair of channels per printer, each served by its own processor, and a closed
    // properties dialog is reported on the `XPSRD` channel that opened it; no test runs a session with the channels.
    pub(crate) fn attach(drdynvc: DrdynvcClient, input_sender: &RdpInputSender) -> (DrdynvcClient, Self) {
        let printers = EasyPrintPrinters::new();
        let ticket_printers = printers.clone();
        let driver_printers = printers.clone();
        let input_sender = input_sender.clone();
        let completion: ironrdp_rdpdr_native::easy_print::PropertiesDialogCompletion =
            Arc::new(move |channel_id, outcome| {
                // Dialogs close on their own threads, outside the async runtime.
                if !input_sender.blocking_send(RdpInputEvent::EasyPrintDialogClosed { channel_id, outcome }) {
                    debug!(
                        channel_id,
                        "Dropping a properties dialog result after the session ended"
                    );
                }
            });
        let drdynvc = drdynvc
            .with_dynamic_channel_factory(TICKET_CHANNEL_NAME, move || {
                let handler: Box<dyn PrintTicketHandler> = match WindowsPrintTicketHandler::new(ticket_printers.clone())
                {
                    Ok(handler) => Box::new(handler),
                    Err(error) => {
                        warn!(%error, "Failed to start the print ticket worker");
                        Box::new(UnavailablePrintTicketHandler)
                    }
                };
                PrintTicketClient::new(handler)
            })
            .with_dynamic_channel_factory(DRIVER_CHANNEL_NAME, move || {
                PrinterDriverClient::new(Box::new(WindowsPrinterDriverHandler::new(
                    driver_printers.clone(),
                    Arc::clone(&completion),
                )))
            });
        (drdynvc, Self { printers })
    }

    /// Announces `printers` in XPS mode and records their local queues for the Easy Print channels.
    pub(crate) fn prepare_printers(&self, printers: &mut [RdpdrPrinter]) {
        for printer in printers.iter_mut() {
            *printer = printer.clone().with_xps(true);
        }
        self.printers.set(
            printers
                .iter()
                .map(|printer| (printer.device_id(), printer.name().to_owned())),
        );
    }
}

/// Answers every print ticket call with `E_NOTIMPL`, when the print ticket worker cannot start.
struct UnavailablePrintTicketHandler;

impl PrintTicketHandler for UnavailablePrintTicketHandler {}

/// Reports a properties dialog closed by the user on the `XPSRD` channel that opened it.
pub(crate) fn process_dialog_closed(
    active_stage: &mut ActiveStage,
    channel_id: u32,
    outcome: PropertiesDialogOutcome,
) -> Option<DvcMessageBatch> {
    let drdynvc = active_stage.get_svc_processor_mut::<DrdynvcClient>()?;
    let Some(mut client) = drdynvc.get_dvc_by_channel_id_mut::<PrinterDriverClient>(channel_id) else {
        debug!(channel_id, "Dropping a properties dialog result for a closed channel");
        return None;
    };
    let messages = match outcome {
        PropertiesDialogOutcome::Printer {
            return_value,
            error_code,
        } => client
            .processor_mut()
            .complete_printer_properties(return_value, error_code),
        PropertiesDialogOutcome::Document {
            return_value,
            error_code,
            devmode,
        } => client
            .processor_mut()
            .complete_document_properties(return_value, error_code, devmode),
    };
    match messages.and_then(|messages| DvcMessageBatch::try_new(channel_id, messages)) {
        Ok(batch) => Some(batch),
        Err(error) => {
            warn!(channel_id, %error, "Failed to report a properties dialog result");
            None
        }
    }
}
