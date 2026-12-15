//! Easy Print ([MS-RDPEXPS]) for the redirected printers.
//!
//! The printers are announced on the device redirection channel in XPS mode, and the server's Easy Print driver opens one
//! `TSVCTKT` and one `XPSRD` channel per printer, naming it by the DeviceId it was announced with. The handlers of
//! `ironrdp-rdpdr-native` resolve that ID to the local queue through a table this module fills when the device
//! redirection channel is built.
//!
//! [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::backend::RdpdrPrinter;
use ironrdp_rdpdr_native::easy_print::{
    EasyPrintPrinters, PropertiesDialogCompletion, PropertiesDialogOutcome, WindowsPrintTicketHandler,
    WindowsPrinterDriverHandler,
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
    // UNTESTED: a server opens one pair of channels per printer, each served by its own processor, a closed properties
    // dialog is reported on the `XPSRD` channel that opened it and dropped once another processor serves that ID, and a
    // channel whose processor failed is closed; no test runs a session with the channels.
    pub(crate) fn attach(drdynvc: DrdynvcClient, input_sender: &RdpInputSender) -> (DrdynvcClient, Self) {
        let printers = EasyPrintPrinters::new();
        let ticket_printers = printers.clone();
        let driver_printers = printers.clone();
        let ticket_sender = input_sender.clone();
        let driver_sender = input_sender.clone();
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
                EasyPrintChannel::new(PrintTicketClient::new(handler), ticket_sender.clone())
            })
            .with_dynamic_channel_factory(DRIVER_CHANNEL_NAME, move || {
                let token = NEXT_PROCESSOR_TOKEN.fetch_add(1, Ordering::Relaxed);
                let input_sender = driver_sender.clone();
                let completion: PropertiesDialogCompletion = Arc::new(move |channel_id, outcome| {
                    // Dialogs close on their own threads, outside the async runtime.
                    let event = RdpInputEvent::EasyPrintDialogClosed {
                        channel_id,
                        token,
                        outcome,
                    };
                    if !input_sender.blocking_send(event) {
                        debug!(
                            channel_id,
                            "Dropping a properties dialog result after the session ended"
                        );
                    }
                });
                let client = PrinterDriverClient::new(Box::new(WindowsPrinterDriverHandler::new(
                    driver_printers.clone(),
                    completion,
                )));
                EasyPrintChannel::new(client, driver_sender.clone()).with_token(token)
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

/// Source of the tokens that tell `XPSRD` processors apart, unique in the process so that they hold across reconnections.
static NEXT_PROCESSOR_TOKEN: AtomicU64 = AtomicU64::new(1);

/// An Easy Print processor that reports a protocol violation, so that the session closes its channel.
///
/// A dialog result names its channel by ID, which a channel the server opens later can take over, so an `XPSRD`
/// processor also carries a token that its dialog results repeat.
pub(crate) struct EasyPrintChannel<P> {
    processor: P,
    token: u64,
    input_sender: RdpInputSender,
    /// Whether the failure was reported since the channel started.
    failure_reported: bool,
}

impl<P> EasyPrintChannel<P> {
    fn new(processor: P, input_sender: RdpInputSender) -> Self {
        Self {
            processor,
            token: 0,
            input_sender,
            failure_reported: false,
        }
    }

    fn with_token(mut self, token: u64) -> Self {
        self.token = token;
        self
    }
}

/// An Easy Print processor that stops answering after a protocol violation.
pub(crate) trait EasyPrintProcessor: DvcProcessor {
    fn failed(&self) -> bool;
}

impl EasyPrintProcessor for PrintTicketClient {
    fn failed(&self) -> bool {
        PrintTicketClient::failed(self)
    }
}

impl EasyPrintProcessor for PrinterDriverClient {
    fn failed(&self) -> bool {
        PrinterDriverClient::failed(self)
    }
}

impl_as_any!(EasyPrintChannel<PrintTicketClient>);
impl_as_any!(EasyPrintChannel<PrinterDriverClient>);

impl<P: EasyPrintProcessor> DvcProcessor for EasyPrintChannel<P>
where
    Self: ironrdp_core::AsAny,
{
    fn channel_name(&self) -> &str {
        self.processor.channel_name()
    }

    fn max_message_size(&self) -> Option<usize> {
        self.processor.max_message_size()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.failure_reported = false;
        self.processor.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let messages = self.processor.process(channel_id, payload)?;
        if self.processor.failed() && !self.failure_reported {
            self.failure_reported = true;
            // The session handles the event after this message, so the channel closes once its answers are out.
            if let Err(error) = self
                .input_sender
                .try_send(RdpInputEvent::EasyPrintChannelFailed { channel_id })
            {
                warn!(channel_id, %error, "Unable to close a failed Easy Print channel");
            }
        }
        Ok(messages)
    }

    fn close(&mut self, channel_id: u32) {
        self.processor.close(channel_id);
    }
}

impl<P: EasyPrintProcessor> DvcClientProcessor for EasyPrintChannel<P> where Self: ironrdp_core::AsAny {}

/// Closes an Easy Print channel whose processor failed, returning the Close PDU with the tunnel the channel was on.
pub(crate) fn close_failed_channel(
    active_stage: &mut ActiveStage,
    channel_id: u32,
) -> Option<(DvcMessageBatch, Option<SoftSyncTunnelType>)> {
    let drdynvc = active_stage.get_svc_processor_mut::<DrdynvcClient>()?;
    // The channel may have closed, and its ID gone to another channel, since the failure was reported.
    let failed = drdynvc
        .get_dvc_by_channel_id::<EasyPrintChannel<PrintTicketClient>>(channel_id)
        .is_some_and(|channel| channel.processor().processor.failed())
        || drdynvc
            .get_dvc_by_channel_id::<EasyPrintChannel<PrinterDriverClient>>(channel_id)
            .is_some_and(|channel| channel.processor().processor.failed());
    if !failed {
        return None;
    }
    warn!(channel_id, "Closing an Easy Print channel after a protocol violation");
    drdynvc.close_channel_batch(channel_id)
}

/// Answers every print ticket call with `E_NOTIMPL`, when the print ticket worker cannot start.
struct UnavailablePrintTicketHandler;

impl PrintTicketHandler for UnavailablePrintTicketHandler {}

/// Reports a properties dialog closed by the user on the `XPSRD` channel that opened it, if the processor that opened
/// it, named by `token`, still serves that channel.
pub(crate) fn process_dialog_closed(
    active_stage: &mut ActiveStage,
    channel_id: u32,
    token: u64,
    outcome: PropertiesDialogOutcome,
) -> Option<DvcMessageBatch> {
    let drdynvc = active_stage.get_svc_processor_mut::<DrdynvcClient>()?;
    let Some(mut channel) = drdynvc
        .get_dvc_by_channel_id_mut::<EasyPrintChannel<PrinterDriverClient>>(channel_id)
        .filter(|channel| channel.processor().token == token)
    else {
        debug!(channel_id, "Dropping a properties dialog result for a closed channel");
        return None;
    };
    let client = &mut channel.processor_mut().processor;
    let messages = match outcome {
        PropertiesDialogOutcome::Printer {
            return_value,
            error_code,
        } => client.complete_printer_properties(return_value, error_code),
        PropertiesDialogOutcome::Document {
            return_value,
            error_code,
            devmode,
        } => client.complete_document_properties(return_value, error_code, devmode),
    };
    match messages.and_then(|messages| DvcMessageBatch::try_new(channel_id, messages)) {
        Ok(batch) => Some(batch),
        Err(error) => {
            warn!(channel_id, %error, "Failed to report a properties dialog result");
            None
        }
    }
}
