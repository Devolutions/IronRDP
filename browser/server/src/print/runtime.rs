//! The RDPDR side of printing: takes the printers a client redirects in XPS mode, renders print jobs, and sends them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::Pixmap;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_rdpdr::pdu::epc::PrinterAnnounce;
use ironrdp_server::{RdpdrServerBackend, RdpdrServerFactory, RdpdrServerMessage, ServerEvent, ServerEventSender};
use tokio::sync::mpsc::UnboundedSender;

use super::{MAX_PAGES, Page, Printer, offer_order, xps_document};

/// Bytes of a job sent per write request.
const CHUNK: usize = 64 * 1024;
/// The resolution pages are rasterized at, in pixels per inch.
pub const DPI: f32 = 300.0;
/// The longest side of a rasterized page in pixels, which lowers the resolution of very large pages.
const MAX_PIXELS: f32 = 12_000.0;

/// Rasterizes each page of `pdf` at `dpi` over white.
pub fn render_pdf(pdf: Vec<u8>, dpi: f32) -> anyhow::Result<Vec<Page>> {
    let pdf = Pdf::new(pdf).map_err(|error| anyhow::anyhow!("unreadable PDF ({error:?})"))?;
    let pages = pdf.pages();
    anyhow::ensure!(!pages.is_empty(), "the PDF has no page");
    anyhow::ensure!(
        pages.len() <= MAX_PAGES,
        "the page has more than {MAX_PAGES} pages to print"
    );
    let cache = RenderCache::new();
    let interpreter = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let mut rendered = Vec::with_capacity(pages.len());
    for page in pages.iter() {
        let (width, height) = page.render_dimensions();
        anyhow::ensure!(0.0 < width && 0.0 < height, "a page has no area");
        let scale = (dpi / 72.0).min(MAX_PIXELS / width.max(height));
        let pixmap = render(
            page,
            &cache,
            &interpreter,
            &settings,
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        anyhow::ensure!(0 < pixmap.width() && 0 < pixmap.height(), "a page rendered empty");
        rendered.push(Page {
            width: f64::from(width) * 96.0 / 72.0,
            height: f64::from(height) * 96.0 / 72.0,
            png: encode_png(&pixmap)?,
            pixels: (u32::from(pixmap.width()), u32::from(pixmap.height())),
        });
    }
    Ok(rendered)
}

/// `pixmap`, opaque, as a PNG of 96 pixels per inch: grayscale when every pixel is gray, else RGB.
fn encode_png(pixmap: &Pixmap) -> anyhow::Result<Vec<u8>> {
    let rgba = pixmap.data_as_u8_slice();
    let gray = rgba
        .chunks_exact(4)
        .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2]);
    let (color, samples): (png::ColorType, Vec<u8>) = if gray {
        (
            png::ColorType::Grayscale,
            rgba.chunks_exact(4).map(|pixel| pixel[0]).collect(),
        )
    } else {
        (
            png::ColorType::Rgb,
            rgba.chunks_exact(4)
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
                .collect(),
        )
    };
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, u32::from(pixmap.width()), u32::from(pixmap.height()));
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    // 96 pixels per inch, so the XPS page's image Viewbox is its size in pixels.
    encoder.set_pixel_dims(Some(png::PixelDimensions {
        xppu: 3780,
        yppu: 3780,
        unit: png::Unit::Meter,
    }));
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&samples)?;
    writer.finish()?;
    Ok(png)
}

/// What a print job came to.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub job: u64,
    /// The printer's name.
    pub printer: String,
    /// The job's title.
    pub title: String,
    /// Why the job failed, if it did.
    pub result: Result<(), String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Create,
    Write,
    Close,
}

#[derive(Debug)]
struct Pending {
    device: u32,
    kind: Kind,
    /// The job the request is for, or `None` for closing a handle a stopped job left open.
    job: Option<u64>,
    /// Bytes a write request sends.
    length: usize,
}

#[derive(Debug)]
struct Job {
    id: u64,
    device: u32,
    printer: String,
    title: String,
    data: Vec<u8>,
    /// Bytes the client confirmed writing.
    sent: usize,
    /// The job's file on the client, once it opened.
    open: Option<u32>,
    /// The job was opened and its handle closed.
    closed: bool,
    /// Why the job stopped; it finishes once its handle is closed.
    error: Option<String>,
}

#[derive(Debug)]
struct State {
    enabled: bool,
    dpi: f32,
    /// Counts connections, so callbacks of an earlier one change nothing.
    epoch: u64,
    sender: Option<UnboundedSender<ServerEvent>>,
    printers: BTreeMap<u32, Printer>,
    /// The one request awaiting its completion.
    pending: Option<Pending>,
    /// Handles of stopped jobs, closed before anything else is sent.
    stale: Vec<(u32, u32)>,
    /// The job being sent, then those waiting their turn.
    queue: VecDeque<Job>,
    /// Jobs being rendered, by identifier, with their printer and title.
    rendering: BTreeMap<u64, (String, String)>,
    next_job: u64,
    outcomes: VecDeque<Outcome>,
}

/// Printing on the client's printers, shared by the browser and its RDP connection.
#[derive(Clone, Debug)]
pub struct Printers(Arc<Mutex<State>>);

impl Printers {
    /// Printing at `dpi`, taking the client's printers when `enabled`.
    pub fn new(enabled: bool, dpi: f32) -> Self {
        Self(Arc::new(Mutex::new(State {
            enabled,
            dpi,
            epoch: 0,
            sender: None,
            printers: BTreeMap::new(),
            pending: None,
            stale: Vec::new(),
            queue: VecDeque::new(),
            rendering: BTreeMap::new(),
            next_job: 1,
            outcomes: VecDeque::new(),
        })))
    }

    /// The printers the client redirects, its default first.
    pub fn printers(&self) -> Vec<Printer> {
        let mut printers: Vec<Printer> = self.lock().printers.values().cloned().collect();
        offer_order(&mut printers);
        printers
    }

    /// What the bar shows while jobs render or go to the client, if any do.
    pub fn status(&self) -> Option<String> {
        let state = self.lock();
        let (printer, title) = state
            .queue
            .front()
            .map(|job| (job.printer.as_str(), job.title.as_str()))
            .or_else(|| {
                state
                    .rendering
                    .values()
                    .next()
                    .map(|(printer, title)| (printer.as_str(), title.as_str()))
            })?;
        let progress = match state.queue.front() {
            Some(job) if !job.data.is_empty() => format!(" ({}%)", job.sent * 100 / job.data.len()),
            _ => String::new(),
        };
        Some(format!("Printing \u{201c}{title}\u{201d} on {printer}{progress}"))
    }

    /// Prints the PDF at `pdf`, which it then deletes, on the printer `device`, and returns the job's identifier.
    ///
    /// The pages render on a thread of their own; the job then waits its turn for the client.
    pub fn print(&self, device: u32, title: String, pdf: PathBuf) -> u64 {
        let mut state = self.lock();
        let id = state.next_job;
        state.next_job += 1;
        let Some(printer) = state.printers.get(&device).map(|printer| printer.name.clone()) else {
            drop(state);
            let _ = std::fs::remove_file(&pdf);
            self.lock().outcomes.push_back(Outcome {
                job: id,
                printer: String::new(),
                title,
                result: Err("The printer was disconnected.".to_owned()),
            });
            return id;
        };
        state.rendering.insert(id, (printer.clone(), title.clone()));
        let epoch = state.epoch;
        let dpi = state.dpi;
        drop(state);

        let printers = self.clone();
        let spawned = std::thread::Builder::new().name("print-render".to_owned()).spawn({
            let printer = printer.clone();
            let title = title.clone();
            move || {
                let started = Instant::now();
                let document = std::fs::read(&pdf)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| render_pdf(bytes, dpi))
                    .and_then(|pages| {
                        let count = pages.len();
                        xps_document(&pages, &title).map(|document| (count, document))
                    });
                let _ = std::fs::remove_file(&pdf);
                match &document {
                    Ok((pages, document)) => tracing::info!(
                        pages,
                        bytes = document.len(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "Print job rendered"
                    ),
                    Err(error) => tracing::warn!(%error, "Print job did not render"),
                }
                printers.rendered(
                    id,
                    epoch,
                    device,
                    printer,
                    title,
                    document.map(|(_, document)| document),
                );
            }
        });
        if let Err(error) = spawned {
            tracing::warn!(%error, "Could not start rendering a print job");
            self.rendered(
                id,
                epoch,
                device,
                printer,
                title,
                Err(anyhow::anyhow!("could not start rendering")),
            );
        }
        id
    }

    /// Queues the job `id` once its document rendered.
    fn rendered(
        &self,
        id: u64,
        epoch: u64,
        device: u32,
        printer: String,
        title: String,
        document: anyhow::Result<Vec<u8>>,
    ) {
        let mut state = self.lock();
        state.rendering.remove(&id);
        let error = match document {
            Err(_) => Some("The page could not be prepared for printing.".to_owned()),
            Ok(_) if state.epoch != epoch || !state.printers.contains_key(&device) => {
                Some("The printer was disconnected.".to_owned())
            }
            Ok(document) => {
                state.queue.push_back(Job {
                    id,
                    device,
                    printer: printer.clone(),
                    title: title.clone(),
                    data: document,
                    sent: 0,
                    open: None,
                    closed: false,
                    error: None,
                });
                None
            }
        };
        if let Some(error) = error {
            state.outcomes.push_back(Outcome {
                job: id,
                printer,
                title,
                result: Err(error),
            });
        }
        advance(&mut state);
    }

    /// Takes what finished jobs came to.
    ///
    /// A request waits as long as the client takes to answer it, because the client's print path can wait for its
    /// user: Microsoft Print to PDF holds a job's first write until the user picks the file to save. A client that
    /// never answers holds up later jobs until it disconnects.
    pub fn poll(&self) -> Vec<Outcome> {
        self.lock().outcomes.drain(..).collect()
    }

    /// Forgets the client that disconnected: its printers and the jobs waiting for them.
    pub fn disconnected(&self) {
        let mut state = self.lock();
        state.printers.clear();
        state.pending = None;
        state.stale.clear();
        fail_jobs(&mut state, "The client disconnected.");
    }

    /// Forwards requests to the client through `sender`.
    pub fn set_sender(&self, sender: UnboundedSender<ServerEvent>) {
        self.lock().sender = Some(sender);
    }

    /// Starts a connection, forgetting the previous one's printers and requests.
    fn connect(&self) -> Connection {
        let mut state = self.lock();
        state.epoch += 1;
        state.printers.clear();
        state.pending = None;
        state.stale.clear();
        fail_jobs(&mut state, "The client reconnected.");
        Connection {
            printers: self.clone(),
            epoch: state.epoch,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("print state poisoned")
    }
}

/// Ends every queued job with `error`, without closing their handles, which the client no longer has.
fn fail_jobs(state: &mut State, error: &str) {
    for job in state.queue.drain(..) {
        state.outcomes.push_back(Outcome {
            job: job.id,
            printer: job.printer,
            title: job.title,
            result: Err(job.error.unwrap_or_else(|| error.to_owned())),
        });
    }
}

/// Sends the next request, unless one awaits its completion; finishes the front job once nothing is left to send
/// for it.
fn advance(state: &mut State) {
    while state.pending.is_none() {
        if let Some((device, file_id)) = state.stale.pop() {
            send(
                state,
                device,
                Kind::Close,
                None,
                0,
                RdpdrServerMessage::Close {
                    device_id: device,
                    file_id,
                },
            );
            continue;
        }
        let Some(job) = state.queue.front_mut() else {
            return;
        };
        let (id, device) = (job.id, job.device);
        let next = match job.open {
            _ if job.closed => None,
            None if job.error.is_some() => None,
            None => Some((
                Kind::Create,
                0,
                // A printer takes no path, access or disposition: the server opens a print job on it.
                RdpdrServerMessage::Create {
                    device_id: device,
                    path: String::new(),
                    desired_access: DesiredAccess::empty(),
                    create_disposition: CreateDisposition::FILE_OPEN,
                    create_options: CreateOptions::empty(),
                },
            )),
            Some(file_id) if job.error.is_some() || job.data.len() <= job.sent => Some((
                Kind::Close,
                0,
                RdpdrServerMessage::Close {
                    device_id: device,
                    file_id,
                },
            )),
            Some(file_id) => {
                let end = job.data.len().min(job.sent + CHUNK);
                Some((
                    Kind::Write,
                    end - job.sent,
                    RdpdrServerMessage::Write {
                        device_id: device,
                        file_id,
                        data: job.data[job.sent..end].to_vec(),
                        offset: job.sent as u64,
                    },
                ))
            }
        };
        match next {
            Some((kind, length, message)) => send(state, device, kind, Some(id), length, message),
            None => {
                let job = state.queue.pop_front().expect("the front job");
                let result = job.error.map_or(Ok(()), Err);
                match &result {
                    Ok(()) => tracing::info!(bytes = job.data.len(), "Print job sent to the client"),
                    Err(error) => tracing::warn!(error, "Print job failed"),
                }
                state.outcomes.push_back(Outcome {
                    job: job.id,
                    printer: job.printer,
                    title: job.title,
                    result,
                });
            }
        }
    }
}

fn send(state: &mut State, device: u32, kind: Kind, job: Option<u64>, length: usize, message: RdpdrServerMessage) {
    let sent = state
        .sender
        .as_ref()
        .is_some_and(|sender| sender.send(ServerEvent::Rdpdr(message)).is_ok());
    if sent {
        state.pending = Some(Pending {
            device,
            kind,
            job,
            length,
        });
        return;
    }
    tracing::warn!("RDPDR channel unavailable for printing");
    state.stale.clear();
    for job in &mut state.queue {
        job.open = None;
        job.closed = true;
        job.error
            .get_or_insert_with(|| "The client's printers are unavailable.".to_owned());
    }
}

/// The RDPDR connection of printing, which only acts while its connection is the current one.
#[derive(Debug)]
struct Connection {
    printers: Printers,
    epoch: u64,
}

impl Connection {
    /// The state, while this connection is the current one.
    fn state(&self) -> Option<MutexGuard<'_, State>> {
        let state = self.printers.lock();
        (state.epoch == self.epoch).then_some(state)
    }

    /// Takes the client's printer `device`, if printing is enabled and the client takes XPS documents for it.
    fn announce(&self, device: &DeviceAnnounceHeader) -> bool {
        let Some(mut state) = self.state() else {
            return false;
        };
        if !state.enabled || device.device_type() != DeviceType::Print {
            return false;
        }
        let printer = match device.printer_announce() {
            Some(Ok(printer)) => printer,
            Some(Err(error)) => {
                tracing::warn!(%error, "Ignoring a malformed printer announce");
                return false;
            }
            None => return false,
        };
        if !printer.supports_xps() {
            tracing::info!(
                driver = %printer.driver_name,
                "Ignoring a printer the client does not print XPS on"
            );
            return false;
        }
        // The name is only shown to the user, so an unpaired surrogate in it may become U+FFFD.
        let printer_name = printer.printer_name.to_native_lossy();
        let name = if printer_name.trim().is_empty() {
            device.preferred_dos_name().to_owned()
        } else {
            printer_name.into_owned()
        };
        tracing::info!(
            device = device.device_id(),
            default = printer.is_default(),
            "Client printer redirected"
        );
        state.printers.insert(
            device.device_id(),
            Printer {
                id: device.device_id(),
                name,
                default: printer.is_default(),
            },
        );
        true
    }

    /// Forgets the removed printers `ids`, failing the jobs for them.
    fn remove(&self, ids: &[u32]) {
        let Some(mut state) = self.state() else {
            return;
        };
        for id in ids {
            state.printers.remove(id);
        }
        state.stale.retain(|(device, _)| !ids.contains(device));
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| ids.contains(&pending.device))
        {
            state.pending = None;
        }
        for job in &mut state.queue {
            if ids.contains(&job.device) {
                job.open = None;
                job.closed = true;
                job.error
                    .get_or_insert_with(|| "The printer was disconnected.".to_owned());
            }
        }
        advance(&mut state);
    }

    /// Forgets every printer, as the client restarts the channel.
    fn reinitialize(&self) {
        let Some(mut state) = self.state() else {
            return;
        };
        state.printers.clear();
        state.pending = None;
        state.stale.clear();
        fail_jobs(&mut state, "The client restarted its device redirection.");
    }

    /// Takes the completion of the pending request of `kind` on `device`, if it answers it.
    fn complete(&self, device: u32, kind: Kind) -> Option<(MutexGuard<'_, State>, Pending)> {
        let mut state = self.state()?;
        let matches = state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.device == device && pending.kind == kind);
        if !matches {
            tracing::warn!(device, ?kind, "Unexpected print completion");
            return None;
        }
        let pending = state.pending.take()?;
        Some((state, pending))
    }

    fn on_create(&self, response: &DeviceCreateResponse) {
        let reply = &response.device_io_reply;
        let Some((mut state, pending)) = self.complete(reply.device_id, Kind::Create) else {
            return;
        };
        let succeeded = reply.io_status == NtStatus::SUCCESS;
        match state.queue.front_mut().filter(|job| Some(job.id) == pending.job) {
            Some(job) if succeeded => job.open = Some(response.file_id),
            Some(job) => {
                tracing::warn!(status = ?reply.io_status, "Client printer refused a print job");
                job.error = Some("The printer refused the job.".to_owned());
            }
            None if succeeded => state.stale.push((reply.device_id, response.file_id)),
            None => {}
        }
        advance(&mut state);
    }

    fn on_write(&self, response: &DeviceWriteResponse) {
        let reply = &response.device_io_reply;
        let Some((mut state, pending)) = self.complete(reply.device_id, Kind::Write) else {
            return;
        };
        if let Some(job) = state.queue.front_mut().filter(|job| Some(job.id) == pending.job) {
            let written = usize::try_from(response.length).unwrap_or(usize::MAX);
            if reply.io_status != NtStatus::SUCCESS || written != pending.length {
                tracing::warn!(status = ?reply.io_status, written, "Client printer did not take print data");
                job.error = Some("The printer stopped taking the job.".to_owned());
            } else {
                job.sent += written;
            }
        }
        advance(&mut state);
    }

    fn on_close(&self, response: &DeviceCloseResponse) {
        let reply = &response.device_io_response;
        let Some((mut state, pending)) = self.complete(reply.device_id, Kind::Close) else {
            return;
        };
        if let Some(job) = state.queue.front_mut().filter(|job| Some(job.id) == pending.job) {
            job.open = None;
            job.closed = true;
            if reply.io_status != NtStatus::SUCCESS {
                tracing::warn!(status = ?reply.io_status, "Client printer did not finish a print job");
                job.error
                    .get_or_insert_with(|| "The printer did not finish the job.".to_owned());
            }
        }
        advance(&mut state);
    }
}

/// Routes the RDPDR channel's printers to printing, and every other device to `inner`.
pub fn router(inner: Box<dyn RdpdrServerFactory>, printers: Printers) -> Box<dyn RdpdrServerFactory> {
    Box::new(RouterFactory { inner, printers })
}

struct RouterFactory {
    inner: Box<dyn RdpdrServerFactory>,
    printers: Printers,
}

impl ServerEventSender for RouterFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.inner.set_sender(sender.clone());
        self.printers.set_sender(sender);
    }
}

impl RdpdrServerFactory for RouterFactory {
    fn build_backend(&self) -> Box<dyn RdpdrServerBackend> {
        let enabled = self.printers.lock().enabled;
        Box::new(Router {
            inner: self.inner.build_backend(),
            printers: self.printers.connect(),
            enabled,
            devices: BTreeSet::new(),
        })
    }
}

#[derive(Debug)]
struct Router {
    inner: Box<dyn RdpdrServerBackend>,
    printers: Connection,
    /// Whether the server invites the client's printers.
    enabled: bool,
    /// The devices printing took.
    devices: BTreeSet<u32>,
}

impl_as_any!(Router);

impl Router {
    /// Splits `ids` into the printers, which it forgets, and the rest.
    fn split(&mut self, ids: &[u32]) -> (Vec<u32>, Vec<u32>) {
        let (ours, theirs): (Vec<u32>, Vec<u32>) = ids.iter().partition(|id| self.devices.contains(id));
        for id in &ours {
            self.devices.remove(id);
        }
        (ours, theirs)
    }
}

/// Routes completions of requests printing never sends to the inner backend, unless they name a printer.
macro_rules! inner_completions {
    ($($method:ident($ty:ty) => $($field:ident).+),* $(,)?) => {
        $(fn $method(&mut self, response: &$ty) -> PduResult<()> {
            if self.devices.contains(&response.$($field).+.device_id) {
                tracing::warn!("Unexpected print completion");
                return Ok(());
            }
            self.inner.$method(response)
        })*
    };
}

impl RdpdrServerBackend for Router {
    fn max_message_size(&self) -> Option<usize> {
        self.inner.max_message_size()
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = self.inner.capabilities();
        if self.enabled {
            capabilities.add_printer();
        }
        capabilities
    }

    fn use_xps(&mut self, device_id: u32, printer: &PrinterAnnounce) -> bool {
        // Print jobs are XPS documents, and `announce` takes only printers the client prints XPS on.
        self.devices.contains(&device_id) || self.inner.use_xps(device_id, printer)
    }

    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        let mut answers = self.inner.on_device_announce(devices);
        for device in devices {
            let id = device.device_id();
            let accepted = answers.iter().any(|&(answered, accepted)| answered == id && accepted);
            if accepted || device.device_type() != DeviceType::Print || !self.printers.announce(device) {
                continue;
            }
            self.devices.insert(id);
            match answers.iter_mut().find(|(answered, _)| *answered == id) {
                Some(answer) => answer.1 = true,
                None => answers.push((id, true)),
            }
        }
        answers
    }

    fn on_device_remove(&mut self, ids: &[u32]) {
        let (ours, theirs) = self.split(ids);
        self.printers.remove(&ours);
        self.inner.on_device_remove(&theirs);
    }

    fn try_on_device_remove(&mut self, ids: &[u32]) -> PduResult<()> {
        let (ours, theirs) = self.split(ids);
        self.printers.remove(&ours);
        self.inner.try_on_device_remove(&theirs)
    }

    fn on_reinitialize(&mut self, ids: &[u32]) -> PduResult<()> {
        let (_, theirs) = self.split(ids);
        self.devices.clear();
        self.printers.reinitialize();
        self.inner.on_reinitialize(&theirs)
    }

    fn on_client_name(&mut self, computer_name: &str) {
        self.inner.on_client_name(computer_name);
    }

    fn on_create_complete(&mut self, response: &DeviceCreateResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.printers.on_create(response);
            return Ok(());
        }
        self.inner.on_create_complete(response)
    }

    fn on_write_complete(&mut self, response: &DeviceWriteResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply.device_id) {
            self.printers.on_write(response);
            return Ok(());
        }
        self.inner.on_write_complete(response)
    }

    fn on_close_complete(&mut self, response: &DeviceCloseResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_response.device_id) {
            self.printers.on_close(response);
            return Ok(());
        }
        self.inner.on_close_complete(response)
    }

    fn on_set_information_complete(&mut self, response: &ClientDriveSetInformationResponse) -> PduResult<()> {
        if self.devices.contains(&response.device_io_reply().device_id) {
            tracing::warn!("Unexpected print completion");
            return Ok(());
        }
        self.inner.on_set_information_complete(response)
    }

    inner_completions! {
        on_read_complete(DeviceReadResponse) => device_io_reply,
        on_flush_buffers_complete(DeviceFlushBuffersResponse) => device_io_response,
        on_device_control_complete(DeviceControlResponse) => device_io_reply,
        on_query_information_complete(ClientDriveQueryInformationResponse) => device_io_response,
        on_query_directory_complete(ClientDriveQueryDirectoryResponse) => device_io_reply,
        on_notify_change_directory_complete(ClientDriveNotifyChangeDirectoryResponse) => device_io_reply,
        on_query_volume_information_complete(ClientDriveQueryVolumeInformationResponse) => device_io_reply,
        on_lock_control_complete(ClientDriveLockControlResponse) => device_io_reply,
        on_query_security_complete(ClientDriveQuerySecurityResponse) => device_io_response,
        on_set_security_complete(ClientDriveSetSecurityResponse) => device_io_response,
    }

    fn close(&mut self) {
        self.inner.close();
    }
}
