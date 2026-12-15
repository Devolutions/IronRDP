//! Easy Print ([MS-RDPEXPS]) for the redirected printers.
//!
//! The printers are announced on the device redirection channel in XPS mode, and the server's Easy Print driver opens one
//! `TSVCTKT` and one `XPSRD` channel per printer, naming it by the DeviceId it was announced with. The handlers of
//! `ironrdp-rdpdr-native` resolve that ID to the local queue through a table this module fills when the device
//! redirection channel is built.
//!
//! Each channel's processor runs on a thread of its own, because answering a request calls into the printer driver,
//! which can take as long as the driver likes. The session hands it what the server sends, and its replies come back
//! through the session's input queue.
//!
//! [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::backend::RdpdrPrinter;
use ironrdp_rdpdr_native::easy_print::{
    EasyPrintPrinters, PropertiesDialogCompletion, PropertiesDialogOutcome, WindowsPrintTicketHandler,
    WindowsPrinterDriverHandler,
};
use ironrdp_rdpexps::driver::PrinterDriverClient;
use ironrdp_rdpexps::ticket::{PrintTicketClient, PrintTicketHandler};
use ironrdp_rdpexps::{DRIVER_CHANNEL_NAME, MAX_MESSAGE_SIZE, TICKET_CHANNEL_NAME};
use ironrdp_session::ActiveStage;
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::rdp::{RdpInputEvent, RdpInputSender};

/// How many server messages may wait for a channel's processor before the channel is closed.
///
/// A driver that stops answering holds every later request of its channel; past this many, the channel is closed
/// rather than kept growing.
const MAX_QUEUED_MESSAGES: usize = 64;

/// How long the server waits for a reply ([MS-RDPEXPS 3.1.2]); a later reply is dropped, as the server gave up on it.
///
/// [MS-RDPEXPS 3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
const REPLY_DEADLINE: Duration = Duration::from_secs(60);

/// The Easy Print channels of one connection and the printers they serve.
#[derive(Debug, Clone)]
pub(crate) struct EasyPrint {
    printers: EasyPrintPrinters,
}

impl EasyPrint {
    /// Registers the `TSVCTKT` and `XPSRD` channels, which open once per redirected printer.
    // UNTESTED: a server opens one pair of channels per printer, each served by its own processor, a closed properties
    // dialog is reported on the `XPSRD` channel that opened it, and the session sends a processor's replies only while
    // that processor serves the channel ID and closes a channel whose processor failed; no test runs a session with
    // the channels.
    pub(crate) fn attach(drdynvc: DrdynvcClient, input_sender: &RdpInputSender) -> (DrdynvcClient, Self) {
        let printers = EasyPrintPrinters::new();
        let ticket_printers = printers.clone();
        let driver_printers = printers.clone();
        let ticket_sender = input_sender.clone();
        let driver_sender = input_sender.clone();
        let drdynvc = drdynvc
            .with_dynamic_channel_factory(TICKET_CHANNEL_NAME, move || {
                let printers = ticket_printers.clone();
                EasyPrintChannel::spawn(TICKET_CHANNEL_NAME, ticket_sender.clone(), move |_| {
                    let handler: Box<dyn PrintTicketHandler> = match WindowsPrintTicketHandler::new(printers) {
                        Ok(handler) => Box::new(handler),
                        Err(error) => {
                            warn!(%error, "Failed to start the print ticket worker");
                            Box::new(UnavailablePrintTicketHandler)
                        }
                    };
                    PrintTicketClient::new(handler)
                })
            })
            .with_dynamic_channel_factory(DRIVER_CHANNEL_NAME, move || {
                let printers = driver_printers.clone();
                EasyPrintChannel::spawn(DRIVER_CHANNEL_NAME, driver_sender.clone(), move |commands| {
                    // Dialogs close on their own threads; the outcome goes to the processor that opened the dialog.
                    let completion: PropertiesDialogCompletion = Arc::new(move |channel_id, outcome| {
                        if commands.send(Command::DialogClosed(outcome)).is_err() {
                            debug!(channel_id, "Dropping a properties dialog result for a closed channel");
                        }
                    });
                    PrinterDriverClient::new(Box::new(WindowsPrinterDriverHandler::new(printers, completion)))
                })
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

/// An Easy Print processor, run by a channel worker.
pub(crate) trait EasyPrintProcessor: DvcProcessor {
    /// Returns whether the server violated the protocol, so the channel should be closed.
    fn failed(&self) -> bool;

    /// Reports a properties dialog the processor opened, returning the channel messages to send.
    fn dialog_closed(&mut self, outcome: PropertiesDialogOutcome) -> PduResult<Vec<SvcMessage>> {
        let _ = outcome;
        Ok(Vec::new())
    }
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

    fn dialog_closed(&mut self, outcome: PropertiesDialogOutcome) -> PduResult<Vec<SvcMessage>> {
        match outcome {
            PropertiesDialogOutcome::Printer {
                return_value,
                error_code,
            } => self.complete_printer_properties(return_value, error_code),
            PropertiesDialogOutcome::Document {
                return_value,
                error_code,
                devmode,
            } => self.complete_document_properties(return_value, error_code, devmode),
        }
    }
}

/// What a channel worker is asked to do, in the order the channel saw it.
pub(crate) enum Command {
    Start(u32),
    Process {
        channel_id: u32,
        payload: Vec<u8>,
        received: Instant,
    },
    DialogClosed(PropertiesDialogOutcome),
    Close(u32),
    /// The session dropped the channel's processor.
    Shutdown,
}

/// Source of the tokens that tell channel processors apart, unique in the process so that they hold across
/// reconnections.
static NEXT_PROCESSOR_TOKEN: AtomicU64 = AtomicU64::new(1);

/// State a channel shares with its worker.
#[derive(Default)]
struct Shared {
    /// Server messages handed to the worker and not processed yet.
    queued: AtomicUsize,
    /// Whether the channel failed and its closing was requested.
    failed: AtomicBool,
}

impl Shared {
    /// Marks the channel failed, returning whether it was not already.
    fn fail(&self) -> bool {
        !self.failed.swap(true, Ordering::AcqRel)
    }
}

/// The processor the session registers for an Easy Print channel, which hands the channel's traffic to a worker
/// thread that runs the real processor.
///
/// A worker's replies name their channel by ID, which a channel the server opens later can take over, so they carry
/// the token of the processor that produced them.
pub(crate) struct EasyPrintChannel {
    channel_name: &'static str,
    token: u64,
    commands: Sender<Command>,
    shared: Arc<Shared>,
    input_sender: RdpInputSender,
}

impl EasyPrintChannel {
    /// Starts a worker that runs the processor `build` makes, handing it a sender for its own commands.
    pub(crate) fn spawn<P, B>(channel_name: &'static str, input_sender: RdpInputSender, build: B) -> Self
    where
        P: EasyPrintProcessor + 'static,
        B: FnOnce(Sender<Command>) -> P + Send + 'static,
    {
        let token = NEXT_PROCESSOR_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (commands, receiver) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared::default());
        let worker = Worker {
            token,
            shared: Arc::clone(&shared),
            input_sender: input_sender.clone(),
            channel_id: None,
        };
        let worker_commands = commands.clone();
        let spawned = std::thread::Builder::new()
            .name("ironrdp-easy-print".to_owned())
            .spawn(move || worker.run(build(worker_commands), &receiver));
        if let Err(error) = spawned {
            // The commands then fail to send, which closes the channel at its first message.
            warn!(%error, channel_name, "Failed to start an Easy Print channel worker");
        }
        Self {
            channel_name,
            token,
            commands,
            shared,
            input_sender,
        }
    }

    /// Asks the session to close the channel, once.
    fn fail(&self, channel_id: u32, reason: &'static str) {
        if !self.shared.fail() {
            return;
        }
        warn!(channel_id, reason, "Closing an Easy Print channel");
        let event = RdpInputEvent::EasyPrintChannelFailed {
            channel_id,
            token: self.token,
        };
        if let Err(error) = self.input_sender.try_send(event) {
            warn!(channel_id, %error, "Unable to close a failed Easy Print channel");
        }
    }
}

impl Drop for EasyPrintChannel {
    fn drop(&mut self) {
        // The worker also holds a sender, for dialog results, so it stops on this rather than on disconnection.
        let _ = self.commands.send(Command::Shutdown);
    }
}

impl_as_any!(EasyPrintChannel);

impl DvcProcessor for EasyPrintChannel {
    fn channel_name(&self) -> &str {
        self.channel_name
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        if self.commands.send(Command::Start(channel_id)).is_err() {
            self.fail(channel_id, "the channel worker is gone");
        }
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if self.shared.failed.load(Ordering::Acquire) {
            debug!(channel_id, "Ignoring a message on a failed Easy Print channel");
            return Ok(Vec::new());
        }
        if self.shared.queued.fetch_add(1, Ordering::AcqRel) >= MAX_QUEUED_MESSAGES {
            self.shared.queued.fetch_sub(1, Ordering::AcqRel);
            self.fail(channel_id, "the printer driver stopped answering");
            return Ok(Vec::new());
        }
        let command = Command::Process {
            channel_id,
            payload: payload.to_vec(),
            received: Instant::now(),
        };
        if self.commands.send(command).is_err() {
            self.fail(channel_id, "the channel worker is gone");
        }
        Ok(Vec::new())
    }

    fn close(&mut self, channel_id: u32) {
        let _ = self.commands.send(Command::Close(channel_id));
    }
}

impl DvcClientProcessor for EasyPrintChannel {}

/// The thread that runs an Easy Print processor.
struct Worker {
    token: u64,
    shared: Arc<Shared>,
    input_sender: RdpInputSender,
    channel_id: Option<u32>,
}

impl Worker {
    fn run<P: EasyPrintProcessor>(mut self, mut processor: P, commands: &Receiver<Command>) {
        while let Ok(command) = commands.recv() {
            match command {
                Command::Start(channel_id) => {
                    self.channel_id = Some(channel_id);
                    let messages = processor.start(channel_id);
                    self.send(channel_id, messages, None);
                }
                Command::Process {
                    channel_id,
                    payload,
                    received,
                } => {
                    let messages = processor.process(channel_id, &payload);
                    self.shared.queued.fetch_sub(1, Ordering::AcqRel);
                    let errored = messages.is_err();
                    self.send(channel_id, messages, Some(received));
                    if errored || processor.failed() {
                        self.fail(channel_id);
                    }
                }
                Command::DialogClosed(outcome) => {
                    let Some(channel_id) = self.channel_id else {
                        debug!("Dropping a properties dialog result for a closed channel");
                        continue;
                    };
                    match processor.dialog_closed(outcome) {
                        Ok(messages) => self.deliver(channel_id, messages, None),
                        Err(error) => warn!(channel_id, %error, "Failed to report a properties dialog result"),
                    }
                }
                Command::Close(channel_id) => {
                    processor.close(channel_id);
                    self.channel_id = None;
                }
                Command::Shutdown => break,
            }
        }
    }

    fn send(&self, channel_id: u32, messages: PduResult<Vec<DvcMessage>>, received: Option<Instant>) {
        let messages = messages.and_then(|messages| {
            encode_dvc_messages(channel_id, messages, ChannelFlags::empty())
                .map_err(|error| ironrdp_pdu::encode_err!(error))
        });
        match messages {
            Ok(messages) => self.deliver(channel_id, messages, received),
            Err(error) => warn!(channel_id, %error, "Easy Print processor failed"),
        }
    }

    /// Sends `messages` on the channel through the session, unless the server stopped waiting for them.
    fn deliver(&self, channel_id: u32, messages: Vec<SvcMessage>, received: Option<Instant>) {
        if messages.is_empty() {
            return;
        }
        if received.is_some_and(|received| received.elapsed() > REPLY_DEADLINE) {
            warn!(
                channel_id,
                "Dropping an Easy Print reply the server no longer waits for"
            );
            return;
        }
        let batch = match DvcMessageBatch::try_new(channel_id, messages) {
            Ok(batch) => batch,
            Err(error) => {
                warn!(channel_id, %error, "Failed to send an Easy Print reply");
                return;
            }
        };
        let event = RdpInputEvent::EasyPrintMessages {
            channel_id,
            token: self.token,
            batch,
        };
        if !self.input_sender.blocking_send(event) {
            debug!(channel_id, "Dropping an Easy Print reply after the session ended");
        }
    }

    fn fail(&self, channel_id: u32) {
        if !self.shared.fail() {
            return;
        }
        let event = RdpInputEvent::EasyPrintChannelFailed {
            channel_id,
            token: self.token,
        };
        if !self.input_sender.blocking_send(event) {
            debug!(
                channel_id,
                "Dropping an Easy Print channel failure after the session ended"
            );
        }
    }
}

/// Returns whether the channel `channel_id` is still served by the processor of `token`.
fn serves(active_stage: &mut ActiveStage, channel_id: u32, token: u64) -> bool {
    active_stage
        .get_svc_processor::<DrdynvcClient>()
        .and_then(|drdynvc| drdynvc.get_dvc_by_channel_id::<EasyPrintChannel>(channel_id))
        .is_some_and(|channel| channel.processor().token == token)
}

/// Returns the replies of the processor of `token` to send, unless another processor now serves the channel.
pub(crate) fn accept_messages(
    active_stage: &mut ActiveStage,
    channel_id: u32,
    token: u64,
    batch: DvcMessageBatch,
) -> Option<DvcMessageBatch> {
    if serves(active_stage, channel_id, token) {
        Some(batch)
    } else {
        debug!(channel_id, "Dropping an Easy Print reply for a closed channel");
        None
    }
}

/// Closes the channel of a failed processor, returning the Close PDU with the tunnel the channel was on.
pub(crate) fn close_failed_channel(
    active_stage: &mut ActiveStage,
    channel_id: u32,
    token: u64,
) -> Option<(DvcMessageBatch, Option<SoftSyncTunnelType>)> {
    // The channel may have closed, and its ID gone to another channel, since the failure was reported.
    if !serves(active_stage, channel_id, token) {
        return None;
    }
    active_stage
        .get_svc_processor_mut::<DrdynvcClient>()?
        .close_channel_batch(channel_id)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ironrdp_core::{Encode, EncodeResult, WriteCursor};
    use ironrdp_dvc::DvcEncode;

    use super::*;

    const CHANNEL_ID: u32 = 7;

    /// A reply carrying one byte.
    struct Reply(u8);

    impl Encode for Reply {
        fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
            dst.write_u8(self.0);
            Ok(())
        }

        fn name(&self) -> &'static str {
            "Reply"
        }

        fn size(&self) -> usize {
            1
        }
    }

    impl DvcEncode for Reply {}

    /// A processor that answers each message with its first byte, fails on an empty one, and waits on `gate` before
    /// each answer.
    struct EchoProcessor {
        gate: Arc<Mutex<()>>,
        failed: bool,
    }

    impl_as_any!(EchoProcessor);

    impl DvcProcessor for EchoProcessor {
        fn channel_name(&self) -> &str {
            "ECHO"
        }

        fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }

        fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            let _gate = self.gate.lock().expect("gate");
            match payload.first() {
                Some(&byte) => Ok(vec![Box::new(Reply(byte))]),
                None => {
                    self.failed = true;
                    Ok(Vec::new())
                }
            }
        }
    }

    impl EasyPrintProcessor for EchoProcessor {
        fn failed(&self) -> bool {
            self.failed
        }

        fn dialog_closed(&mut self, _outcome: PropertiesDialogOutcome) -> PduResult<Vec<SvcMessage>> {
            encode_dvc_messages(CHANNEL_ID, vec![Box::new(Reply(0xD1))], ChannelFlags::empty())
                .map_err(|error| ironrdp_pdu::encode_err!(error))
        }
    }

    fn echo_channel() -> (
        EasyPrintChannel,
        tokio::sync::mpsc::Receiver<RdpInputEvent>,
        Arc<Mutex<()>>,
        Sender<Command>,
    ) {
        let (input_sender, events) = RdpInputSender::channel(MAX_QUEUED_MESSAGES * 2);
        let gate = Arc::new(Mutex::new(()));
        let worker_gate = Arc::clone(&gate);
        let (commands_tx, commands_rx) = std::sync::mpsc::channel();
        let mut channel = EasyPrintChannel::spawn("ECHO", input_sender, move |commands| {
            commands_tx.send(commands).expect("hand over the command sender");
            EchoProcessor {
                gate: worker_gate,
                failed: false,
            }
        });
        let commands = commands_rx.recv().expect("command sender");
        assert!(channel.start(CHANNEL_ID).expect("start").is_empty());
        (channel, events, gate, commands)
    }

    /// The bytes of the one message of a reply event, after the DVC data header.
    fn reply_payload(event: RdpInputEvent, token: u64) -> Vec<u8> {
        let RdpInputEvent::EasyPrintMessages {
            channel_id,
            token: event_token,
            batch,
        } = event
        else {
            panic!("expected Easy Print messages, got {event:?}");
        };
        assert_eq!((channel_id, event_token), (CHANNEL_ID, token));
        let [message] = <[SvcMessage; 1]>::try_from(batch.into_messages()).expect("one message");
        let encoded = message.encode_unframed_pdu().expect("encode");
        // DYNVC_DATA header with a one-byte channel ID.
        encoded[2..].to_vec()
    }

    // oracle: intent the session loop never waits for a printer driver (review of Devolutions/IronRDP#2754)
    #[test]
    fn replies_come_back_through_the_input_queue_in_order() {
        let (mut channel, mut events, gate, _) = echo_channel();
        let held = gate.lock().expect("gate");
        // The driver is busy, yet the channel takes messages without waiting for it.
        assert!(channel.process(CHANNEL_ID, &[1]).expect("process").is_empty());
        assert!(channel.process(CHANNEL_ID, &[2]).expect("process").is_empty());
        assert!(events.try_recv().is_err());
        drop(held);

        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), channel.token),
            [1]
        );
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), channel.token),
            [2]
        );
    }

    // oracle: spec MS-RDPEXPS §3.1.5.1 (a protocol violation drops the channel), reported once
    #[test]
    fn a_failed_processor_asks_once_for_its_channel_to_close() {
        let (mut channel, mut events, _, _) = echo_channel();
        channel.process(CHANNEL_ID, &[]).expect("process");
        let event = events.blocking_recv().expect("failure");
        assert!(
            matches!(event, RdpInputEvent::EasyPrintChannelFailed { channel_id: CHANNEL_ID, token } if token == channel.token),
            "{event:?}"
        );
        // Later messages are ignored, and the failure is not reported again.
        channel.process(CHANNEL_ID, &[3]).expect("process");
        channel.process(CHANNEL_ID, &[]).expect("process");
        drop(channel);
        assert!(events.blocking_recv().is_none());
    }

    // oracle: intent a driver that stops answering closes its channel rather than queueing without bound
    #[test]
    fn a_stalled_driver_closes_the_channel_past_the_queue_limit() {
        let (mut channel, mut events, gate, _) = echo_channel();
        let held = gate.lock().expect("gate");
        // The worker may already hold one message, waiting on the gate.
        for _ in 0..=MAX_QUEUED_MESSAGES {
            channel.process(CHANNEL_ID, &[1]).expect("process");
        }
        let event = events.blocking_recv().expect("failure");
        assert!(
            matches!(event, RdpInputEvent::EasyPrintChannelFailed { channel_id: CHANNEL_ID, token } if token == channel.token),
            "{event:?}"
        );
        drop(held);
    }

    // oracle: intent a properties dialog result reaches the processor whose request opened the dialog
    #[test]
    fn a_dialog_result_is_reported_by_the_channel_worker() {
        let (channel, mut events, _, commands) = echo_channel();
        commands
            .send(Command::DialogClosed(PropertiesDialogOutcome::Printer {
                return_value: 1,
                error_code: 0,
            }))
            .expect("send the dialog result");
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), channel.token),
            [0xD1]
        );
    }

    // oracle: mutant two processors sharing a token, so a reused channel ID takes the replies of the closed one
    #[test]
    fn every_channel_processor_has_its_own_token() {
        let (first, ..) = echo_channel();
        let (second, ..) = echo_channel();
        assert_ne!(first.token, second.token);
    }
}
