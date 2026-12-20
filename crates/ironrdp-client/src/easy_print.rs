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
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Instant;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::RdpdrBackend;
use ironrdp_rdpdr::backend::RdpdrPrinter;
use ironrdp_rdpdr_native::easy_print::{
    EasyPrintPrinters, PropertiesDialogCompletion, PropertiesDialogOutcome, WindowsPrintTicketHandler,
    WindowsPrinterDriverHandler,
};
use ironrdp_rdpexps::driver::PrinterDriverClient;
use ironrdp_rdpexps::ticket::{PrintTicketClient, PrintTicketHandler};
use ironrdp_rdpexps::{DRIVER_CHANNEL_NAME, MAX_MESSAGE_SIZE, TICKET_CHANNEL_NAME};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::rdp::{RdpInputEvent, RdpInputSender};

/// How many bytes of server messages may wait for a channel's processor before the channel is closed: two messages of
/// the largest size.
///
/// A driver that stops answering holds every later request of its channel; past this, the channel is closed rather
/// than kept growing.
const MAX_QUEUED_BYTES: usize = 2 * queue_cost(MAX_MESSAGE_SIZE);

/// How long a request waits for its reply ([MS-RDPEXPS 3.1.2]).
///
/// The server gives up on a reply later than this, so the client drops it. A callback request of the client left
/// unanswered this long fails, and its channel is closed.
///
/// [MS-RDPEXPS 3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
const REPLY_DEADLINE: Duration = Duration::from_secs(60);

/// The bytes a server message of `len` bytes holds while it waits for the processor.
const fn queue_cost(len: usize) -> usize {
    len + size_of::<Command>()
}

/// The Easy Print channels of one connection and the printers they serve.
#[derive(Debug, Clone)]
pub(crate) struct EasyPrint {
    printers: EasyPrintPrinters,
}

impl EasyPrint {
    /// Registers the `TSVCTKT` and `XPSRD` channels, which open once per redirected printer.
    // UNTESTED: a server opens one pair of channels per printer, each served by its own processor, a closed properties
    // dialog is reported on the `XPSRD` channel that opened it, and the session finds the DVC client to check a
    // processor's replies and failure against; no test runs a session with the channels.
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
                        if commands.send(Command::DialogClosed { channel_id, outcome }).is_err() {
                            debug!(channel_id, "Dropping a properties dialog result for a closed channel");
                        }
                    });
                    PrinterDriverClient::new(Box::new(WindowsPrinterDriverHandler::new(printers, completion)))
                })
            });
        (drdynvc, Self { printers })
    }

    /// Announces `printers` in XPS mode and records their local queues for the Easy Print channels, provided `backend`
    /// prints the XPS jobs the server then sends.
    pub(crate) fn prepare_printers(&self, backend: &dyn RdpdrBackend, printers: &mut [RdpdrPrinter]) {
        if !backend.prints_xps() {
            if !printers.is_empty() {
                warn!(
                    "The device redirection backend does not print XPS jobs; printers are redirected without Easy Print"
                );
            }
            self.printers.set(core::iter::empty());
            return;
        }
        for printer in printers.iter_mut() {
            printer.set_xps(true);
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

    /// Returns the callback interfaces whose request the processor sent and the server has not answered yet.
    fn callbacks_awaited(&self) -> Vec<u32> {
        Vec::new()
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

    fn callbacks_awaited(&self) -> Vec<u32> {
        PrinterDriverClient::callbacks_awaited(self).collect()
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
    DialogClosed {
        channel_id: u32,
        outcome: PropertiesDialogOutcome,
    },
    Close(u32),
    /// The session dropped the channel's processor.
    Shutdown,
}

/// Source of the tokens that tell channel processors apart, unique in the process so that they hold across
/// reconnections.
static NEXT_PROCESSOR_TOKEN: AtomicU64 = AtomicU64::new(1);

/// State a channel shares with its worker.
struct Shared {
    /// Tells the channel's processor apart from those that served the channel ID before or after it.
    token: u64,
    /// The [`queue_cost`] of the server messages handed to the worker and not processed yet.
    queued: AtomicUsize,
    /// Whether the channel failed and its closing was requested.
    failed: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            token: NEXT_PROCESSOR_TOKEN.fetch_add(1, Ordering::Relaxed),
            queued: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        }
    }

    /// Marks the channel failed and asks the session once, through `deliver`, to close it.
    ///
    /// A request `deliver` cannot hand over, such as one meeting a full input queue, leaves the channel unmarked, so
    /// the next failure asks again.
    fn request_close(&self, channel_id: u32, reason: &'static str, deliver: impl FnOnce(RdpInputEvent) -> bool) {
        if self.failed.swap(true, Ordering::AcqRel) {
            return;
        }
        warn!(channel_id, reason, "Closing an Easy Print channel");
        let event = RdpInputEvent::EasyPrintChannelFailed {
            channel_id,
            token: self.token,
        };
        if !deliver(event) {
            warn!(
                channel_id,
                "Unable to ask the session to close a failed Easy Print channel"
            );
            self.failed.store(false, Ordering::Release);
        }
    }
}

/// The processor the session registers for an Easy Print channel, which hands the channel's traffic to a worker
/// thread that runs the real processor.
///
/// A worker's replies name their channel by ID, which a channel the server opens later can take over, so they carry
/// the token of the processor that produced them.
pub(crate) struct EasyPrintChannel {
    channel_name: &'static str,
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
        Self::spawn_with_deadline(channel_name, input_sender, REPLY_DEADLINE, build)
    }

    fn spawn_with_deadline<P, B>(
        channel_name: &'static str,
        input_sender: RdpInputSender,
        reply_deadline: Duration,
        build: B,
    ) -> Self
    where
        P: EasyPrintProcessor + 'static,
        B: FnOnce(Sender<Command>) -> P + Send + 'static,
    {
        let (commands, receiver) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared::new());
        let worker = Worker {
            shared: Arc::clone(&shared),
            input_sender: input_sender.clone(),
            reply_deadline,
            callback_deadlines: Vec::new(),
            open_channel: None,
        };
        let worker_commands = commands.clone();
        let spawned = std::thread::Builder::new()
            .name("ironrdp-easy-print".to_owned())
            .spawn(move || worker.run(&mut build(worker_commands), &receiver));
        if let Err(error) = spawned {
            // The commands then fail to send, which closes the channel at its first message.
            warn!(%error, channel_name, "Failed to start an Easy Print channel worker");
        }
        Self {
            channel_name,
            commands,
            shared,
            input_sender,
        }
    }

    /// Asks the session to close the channel, once.
    fn fail(&self, channel_id: u32, reason: &'static str) {
        // The session thread must not wait on its own queue.
        self.shared
            .request_close(channel_id, reason, |event| self.input_sender.try_send(event).is_ok());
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
        let cost = queue_cost(payload.len());
        if MAX_QUEUED_BYTES < self.shared.queued.fetch_add(cost, Ordering::AcqRel) + cost {
            self.shared.queued.fetch_sub(cost, Ordering::AcqRel);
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
    shared: Arc<Shared>,
    input_sender: RdpInputSender,
    /// [`REPLY_DEADLINE`], shorter in tests.
    reply_deadline: Duration,
    /// The callback requests the server has not answered: the callback interface, when its timer expires, and the
    /// channel.
    callback_deadlines: Vec<(u32, Instant, u32)>,
    /// The channel the processor serves, between its start and its close.
    open_channel: Option<u32>,
}

impl Worker {
    fn run(mut self, processor: &mut dyn EasyPrintProcessor, commands: &Receiver<Command>) {
        loop {
            let next_deadline = self
                .callback_deadlines
                .iter()
                .map(|&(_, deadline, channel_id)| (deadline, channel_id))
                .min();
            let command = match next_deadline {
                Some((deadline, channel_id)) => {
                    match commands.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(command) => command,
                        Err(RecvTimeoutError::Timeout) => {
                            self.callback_deadlines.clear();
                            self.fail(channel_id, "the server did not answer a callback request in time");
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match commands.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            match command {
                Command::Start(channel_id) => {
                    self.open_channel = Some(channel_id);
                    let messages = processor.start(channel_id);
                    self.send(channel_id, messages, None);
                }
                Command::Process {
                    channel_id,
                    payload,
                    received,
                } => {
                    let messages = processor.process(channel_id, &payload);
                    self.shared
                        .queued
                        .fetch_sub(queue_cost(payload.len()), Ordering::AcqRel);
                    let errored = messages.is_err();
                    self.send(channel_id, messages, Some(received));
                    if errored || processor.failed() {
                        self.fail(channel_id, "the server violated the protocol");
                    }
                    self.time_callbacks(channel_id, processor.callbacks_awaited());
                }
                Command::DialogClosed { channel_id, outcome } => {
                    match processor.dialog_closed(outcome) {
                        Ok(messages) => self.deliver(channel_id, messages, None),
                        Err(error) => debug!(channel_id, %error, "Dropping a properties dialog result"),
                    }
                    self.time_callbacks(channel_id, processor.callbacks_awaited());
                }
                Command::Close(channel_id) => {
                    self.open_channel = None;
                    processor.close(channel_id);
                    self.callback_deadlines.clear();
                }
                Command::Shutdown => break,
            }
        }
        // The channel went away with the session or the dynamic channel client rather than through a Close, so the
        // processor still has to let go of what it holds, such as an open properties dialog.
        if let Some(channel_id) = self.open_channel {
            processor.close(channel_id);
        }
    }

    /// Starts the timer of each callback request sent on `channel_id` since the last command, and stops those of the
    /// requests answered since, so one timer runs for each interface in `awaited`.
    fn time_callbacks(&mut self, channel_id: u32, awaited: Vec<u32>) {
        self.callback_deadlines
            .retain(|(callback, ..)| awaited.contains(callback));
        for callback in awaited {
            if !self.callback_deadlines.iter().any(|&(timed, ..)| timed == callback) {
                self.callback_deadlines
                    .push((callback, Instant::now() + self.reply_deadline, channel_id));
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
        if received.is_some_and(|received| self.reply_deadline < received.elapsed()) {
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
            token: self.shared.token,
            batch,
        };
        if !self.input_sender.blocking_send(event) {
            debug!(channel_id, "Dropping an Easy Print reply after the session ended");
        }
    }

    fn fail(&self, channel_id: u32, reason: &'static str) {
        self.shared
            .request_close(channel_id, reason, |event| self.input_sender.blocking_send(event));
    }
}

/// Returns whether the channel `channel_id` is still served by the processor of `token`.
fn serves(drdynvc: &DrdynvcClient, channel_id: u32, token: u64) -> bool {
    drdynvc
        .get_dvc_by_channel_id::<EasyPrintChannel>(channel_id)
        .is_some_and(|channel| channel.processor().shared.token == token)
}

/// Returns the replies of the processor of `token` to send, unless another processor now serves the channel.
pub(crate) fn accept_messages(
    drdynvc: &DrdynvcClient,
    channel_id: u32,
    token: u64,
    batch: DvcMessageBatch,
) -> Option<DvcMessageBatch> {
    if serves(drdynvc, channel_id, token) {
        Some(batch)
    } else {
        debug!(channel_id, "Dropping an Easy Print reply for a closed channel");
        None
    }
}

/// Closes the channel of a failed processor, returning the Close PDU with the tunnel the channel was on.
pub(crate) fn close_failed_channel(
    drdynvc: &mut DrdynvcClient,
    channel_id: u32,
    token: u64,
) -> Option<(DvcMessageBatch, Option<SoftSyncTunnelType>)> {
    // The channel may have closed, and its ID gone to another channel, since the failure was reported.
    if !serves(drdynvc, channel_id, token) {
        return None;
    }
    drdynvc.close_channel_batch(channel_id)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ironrdp_core::{Encode, EncodeResult, WriteCursor, encode_vec};
    use ironrdp_dvc::DvcEncode;
    use ironrdp_dvc::pdu::{ClosePdu, CreateRequestPdu, DrdynvcServerPdu};
    use ironrdp_rdpdr::pdu::efs::{DeviceControlRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest};
    use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
    use ironrdp_svc::SvcProcessor as _;

    use super::*;

    const CHANNEL_ID: u32 = 7;

    /// The first byte of the server's response to the echo processor's callback request.
    const CALLBACK_RESPONSE: u8 = 0xCB;

    /// A reply deadline short enough for the tests to outlast.
    const SHORT_DEADLINE: Duration = Duration::from_millis(100);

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
    ///
    /// A closed dialog sends a callback request, answered by a message starting with [`CALLBACK_RESPONSE`].
    #[derive(Default)]
    struct EchoProcessor {
        gate: Arc<Mutex<()>>,
        failed: bool,
        /// The callback interfaces awaited, each request taking the next one.
        callbacks_awaited: Vec<u32>,
        next_callback: u32,
        /// Set when the processor closes.
        closed: Arc<AtomicBool>,
    }

    impl_as_any!(EchoProcessor);

    impl DvcProcessor for EchoProcessor {
        fn channel_name(&self) -> &str {
            "ECHO"
        }

        fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }

        fn close(&mut self, _channel_id: u32) {
            self.closed.store(true, Ordering::Release);
        }

        fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            let _gate = self.gate.lock().expect("gate");
            match payload.first() {
                Some(&CALLBACK_RESPONSE) => {
                    let callback = payload.get(1).copied().map(u32::from);
                    self.callbacks_awaited.retain(|&awaited| Some(awaited) != callback);
                    Ok(Vec::new())
                }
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
            self.next_callback += 1;
            self.callbacks_awaited.push(self.next_callback);
            encode_dvc_messages(CHANNEL_ID, vec![Box::new(Reply(0xD1))], ChannelFlags::empty())
                .map_err(|error| ironrdp_pdu::encode_err!(error))
        }

        fn callbacks_awaited(&self) -> Vec<u32> {
            self.callbacks_awaited.clone()
        }
    }

    fn echo_channel() -> (
        EasyPrintChannel,
        tokio::sync::mpsc::Receiver<RdpInputEvent>,
        Arc<Mutex<()>>,
        Sender<Command>,
    ) {
        echo_channel_with_deadline(REPLY_DEADLINE)
    }

    fn echo_channel_with_deadline(
        reply_deadline: Duration,
    ) -> (
        EasyPrintChannel,
        tokio::sync::mpsc::Receiver<RdpInputEvent>,
        Arc<Mutex<()>>,
        Sender<Command>,
    ) {
        let (input_sender, events) = RdpInputSender::channel(16);
        let gate = Arc::new(Mutex::new(()));
        let worker_gate = Arc::clone(&gate);
        let (commands_tx, commands_rx) = std::sync::mpsc::channel();
        let mut channel =
            EasyPrintChannel::spawn_with_deadline("ECHO", input_sender, reply_deadline, move |commands| {
                commands_tx.send(commands).expect("hand over the command sender");
                EchoProcessor {
                    gate: worker_gate,
                    ..EchoProcessor::default()
                }
            });
        let commands = commands_rx.recv().expect("command sender");
        assert!(channel.start(CHANNEL_ID).expect("start").is_empty());
        (channel, events, gate, commands)
    }

    fn token(channel: &EasyPrintChannel) -> u64 {
        channel.shared.token
    }

    fn dialog_closed() -> Command {
        Command::DialogClosed {
            channel_id: CHANNEL_ID,
            outcome: PropertiesDialogOutcome::Printer {
                return_value: 1,
                error_code: 0,
            },
        }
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

    fn assert_channel_failed(event: RdpInputEvent, token: u64) {
        assert!(
            matches!(event, RdpInputEvent::EasyPrintChannelFailed { channel_id: CHANNEL_ID, token: event_token } if event_token == token),
            "{event:?}"
        );
    }

    // oracle: mutant a channel that runs its processor on the session thread, or reorders its replies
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
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [1]
        );
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [2]
        );
    }

    // oracle: spec MS-RDPEXPS §3.1.5.1 (a protocol violation drops the channel), reported once
    #[test]
    fn a_failed_processor_asks_once_for_its_channel_to_close() {
        let (mut channel, mut events, _, _) = echo_channel();
        channel.process(CHANNEL_ID, &[]).expect("process");
        assert_channel_failed(events.blocking_recv().expect("failure"), token(&channel));
        // Later messages are ignored, and the failure is not reported again.
        channel.process(CHANNEL_ID, &[3]).expect("process");
        channel.process(CHANNEL_ID, &[]).expect("process");
        drop(channel);
        assert!(events.blocking_recv().is_none());
    }

    // oracle: mutant a channel that queues without bound, or bounds the number of queued messages rather than their size
    #[test]
    fn a_stalled_driver_closes_the_channel_past_the_queue_limit() {
        let (mut channel, mut events, gate, _) = echo_channel();
        let held = gate.lock().expect("gate");
        let largest = vec![1; MAX_MESSAGE_SIZE];
        // Two messages of the largest size fit, whether or not the worker holds the first one.
        channel.process(CHANNEL_ID, &largest).expect("process");
        channel.process(CHANNEL_ID, &largest).expect("process");
        assert!(events.try_recv().is_err());

        channel.process(CHANNEL_ID, &largest).expect("process");
        assert_channel_failed(events.blocking_recv().expect("failure"), token(&channel));
        drop(held);
    }

    // oracle: mutant a channel that sends a reply later than the server waits for it
    #[test]
    fn a_reply_past_the_deadline_is_dropped() {
        let (mut channel, mut events, gate, _) = echo_channel_with_deadline(SHORT_DEADLINE);
        let held = gate.lock().expect("gate");
        channel.process(CHANNEL_ID, &[1]).expect("process");
        std::thread::sleep(2 * SHORT_DEADLINE);
        drop(held);
        channel.process(CHANNEL_ID, &[2]).expect("process");

        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [2]
        );
    }

    // oracle: mutant a dialog result the worker drops or reports on another channel
    #[test]
    fn a_dialog_result_is_reported_by_the_channel_worker() {
        let (channel, mut events, _, commands) = echo_channel();
        commands.send(dialog_closed()).expect("send the dialog result");
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [0xD1]
        );
    }

    // oracle: spec MS-RDPEXPS §3.1.2 (a request whose reply does not arrive in time disconnects its channel)
    #[test]
    fn an_unanswered_callback_request_closes_the_channel() {
        let (channel, mut events, _, commands) = echo_channel_with_deadline(SHORT_DEADLINE);
        commands.send(dialog_closed()).expect("send the dialog result");
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [0xD1]
        );

        assert_channel_failed(events.blocking_recv().expect("failure"), token(&channel));
    }

    // oracle: spec MS-RDPEXPS §3.1.2 (the timer of a request whose reply arrives does not expire)
    #[test]
    fn an_answered_callback_request_keeps_the_channel_open() {
        let (mut channel, mut events, _, commands) = echo_channel_with_deadline(SHORT_DEADLINE);
        commands.send(dialog_closed()).expect("send the dialog result");
        channel.process(CHANNEL_ID, &[CALLBACK_RESPONSE, 1]).expect("process");
        assert_eq!(
            reply_payload(events.blocking_recv().expect("reply"), token(&channel)),
            [0xD1]
        );

        std::thread::sleep(3 * SHORT_DEADLINE);
        drop(channel);
        assert!(events.blocking_recv().is_none());
    }

    // oracle: spec MS-RDPEXPS §3.1.2 (each request has its own timer, which only its reply stops)
    #[test]
    fn each_callback_request_keeps_its_own_deadline() {
        let (input_sender, _events) = RdpInputSender::channel(1);
        let mut worker = Worker {
            shared: Arc::new(Shared::new()),
            input_sender,
            reply_deadline: REPLY_DEADLINE,
            callback_deadlines: Vec::new(),
            open_channel: None,
        };
        worker.time_callbacks(CHANNEL_ID, vec![1]);
        let first = worker.callback_deadlines[0];
        std::thread::sleep(Duration::from_millis(5));
        worker.time_callbacks(CHANNEL_ID, vec![1, 2]);
        // The later request is answered first.
        worker.time_callbacks(CHANNEL_ID, vec![1]);

        assert_eq!(worker.callback_deadlines, [first]);
    }

    // oracle: mutant a worker that leaves the processor open, with its properties dialogs, when the channel goes away without a Close
    #[test]
    fn a_channel_dropped_without_a_close_closes_its_processor() {
        let (input_sender, mut events) = RdpInputSender::channel(16);
        let closed = Arc::new(AtomicBool::new(false));
        let processor_closed = Arc::clone(&closed);
        let mut channel = EasyPrintChannel::spawn("ECHO", input_sender, move |_| EchoProcessor {
            closed: processor_closed,
            ..EchoProcessor::default()
        });
        assert!(channel.start(CHANNEL_ID).expect("start").is_empty());

        drop(channel);
        // The worker holds an input sender until it returns.
        assert!(events.blocking_recv().is_none());
        assert!(closed.load(Ordering::Acquire));
    }

    // oracle: mutant two processors sharing a token, so a reused channel ID takes the replies of the closed one
    #[test]
    fn every_channel_processor_has_its_own_token() {
        let (first, ..) = echo_channel();
        let (second, ..) = echo_channel();
        assert_ne!(token(&first), token(&second));
    }

    /// Opens the `ECHO` channel, returning the token of the processor that serves it.
    fn open_echo_channel(drdynvc: &mut DrdynvcClient) -> u64 {
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(CHANNEL_ID, "ECHO".to_owned()));
        drdynvc
            .process(&encode_vec(&create).expect("encode Create Request"))
            .expect("open the channel");
        let channel = drdynvc
            .get_dvc_by_channel_id::<EasyPrintChannel>(CHANNEL_ID)
            .expect("an Easy Print channel");
        token(channel.processor())
    }

    fn reply_batch() -> DvcMessageBatch {
        let messages =
            encode_dvc_messages(CHANNEL_ID, vec![Box::new(Reply(1))], ChannelFlags::empty()).expect("encode");
        DvcMessageBatch::try_new(CHANNEL_ID, messages).expect("batch")
    }

    // oracle: mutant a session that sends a closed processor's replies, or closes the channel for its failure, after the server reopened the channel ID
    #[test]
    fn a_reopened_channel_ignores_the_previous_processor() {
        let (input_sender, _events) = RdpInputSender::channel(16);
        let mut drdynvc = DrdynvcClient::new().with_dynamic_channel_factory("ECHO", move || {
            EasyPrintChannel::spawn("ECHO", input_sender.clone(), |_| EchoProcessor::default())
        });
        let closed = open_echo_channel(&mut drdynvc);
        let close = DrdynvcServerPdu::Close(ClosePdu::new(CHANNEL_ID));
        drdynvc
            .process(&encode_vec(&close).expect("encode Close"))
            .expect("close the channel");
        let reopened = open_echo_channel(&mut drdynvc);

        assert!(accept_messages(&drdynvc, CHANNEL_ID, closed, reply_batch()).is_none());
        assert!(close_failed_channel(&mut drdynvc, CHANNEL_ID, closed).is_none());
        assert!(accept_messages(&drdynvc, CHANNEL_ID, reopened, reply_batch()).is_some());
        assert!(close_failed_channel(&mut drdynvc, CHANNEL_ID, reopened).is_some());
    }

    /// A device redirection backend that prints XPS jobs.
    #[derive(Debug)]
    struct XpsBackend;

    impl_as_any!(XpsBackend);

    impl RdpdrBackend for XpsBackend {
        fn handle_server_device_announce_response(&mut self, _pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
            Ok(())
        }

        fn handle_scard_call(
            &mut self,
            _req: DeviceControlRequest<ScardIoCtlCode>,
            _call: ScardCall,
        ) -> PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn handle_drive_io_request(&mut self, _req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn prints_xps(&self) -> bool {
            true
        }
    }

    fn office_printer() -> Vec<RdpdrPrinter> {
        vec![RdpdrPrinter::new(5, "Office".to_owned(), "Driver".to_owned())]
    }

    // oracle: spec MS-RDPEPC §2.2.2.1 and §3.2.5.1.2 (a printer announced with RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT gets XPS jobs, which the backend must print)
    #[test]
    fn printers_are_announced_for_easy_print_only_with_a_backend_that_prints_xps() {
        let easy_print = EasyPrint {
            printers: EasyPrintPrinters::new(),
        };

        let mut printers = office_printer();
        easy_print.prepare_printers(&XpsBackend, &mut printers);
        assert!(printers[0].xps());
        assert_eq!(easy_print.printers.queue_name(5).as_deref(), Some("Office"));

        let mut printers = office_printer();
        easy_print.prepare_printers(&ironrdp_rdpdr::NoopRdpdrBackend, &mut printers);
        assert!(!printers[0].xps());
        assert_eq!(easy_print.printers.queue_name(5), None);
    }

    // oracle: mutant a close request lost on a full input queue and never made again
    #[test]
    fn a_close_request_that_meets_a_full_queue_is_made_again() {
        let (input_sender, mut events) = RdpInputSender::channel(1);
        let channel = EasyPrintChannel::spawn("ECHO", input_sender.clone(), |_| EchoProcessor::default());
        let filler = RdpInputEvent::EasyPrintChannelFailed {
            channel_id: CHANNEL_ID,
            token: 0,
        };
        input_sender.try_send(filler).expect("fill the input queue");

        channel.fail(CHANNEL_ID, "the printer driver stopped answering");
        assert_channel_failed(events.blocking_recv().expect("filler"), 0);
        channel.fail(CHANNEL_ID, "the printer driver stopped answering");

        assert_channel_failed(events.blocking_recv().expect("failure"), token(&channel));
    }
}
