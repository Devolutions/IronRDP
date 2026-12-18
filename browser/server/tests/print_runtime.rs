#![cfg(feature = "runtime")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_browser::download::{self, runtime::Downloads};
use ironrdp_browser::print::runtime::{Outcome, Printers, render_pdf, router};
use ironrdp_browser::upload::{self, runtime::Uploads};
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_server::{RdpdrServerBackend, RdpdrServerMessage, ServerEvent};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const PRINTER: u32 = 3;
const OTHER_PRINTER: u32 = 4;
const PLAIN_PRINTER: u32 = 5;
const DRIVE: u32 = 7;

/// A one-page US Letter PDF with a red rectangle 72 points from the bottom left corner, 200 by 100 points.
fn pdf() -> Vec<u8> {
    let content = b"1 0 0 rg 72 72 200 100 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            content.len(),
            String::from_utf8_lossy(content)
        ),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

// oracle: PDF 32000-1 8.3.2.3: user space has its origin at the page's lower left corner, in units of 1/72 inch;
// an XPS page is in units of 1/96 inch.
// mutant: a page flipped vertically, rendered at another resolution, or sized in points.
#[test]
fn render_pdf_rasterizes_pages_at_the_resolution_asked_for() {
    let pages = render_pdf(pdf(), 30.0).unwrap();
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert_eq!((page.width, page.height), (816.0, 1056.0));
    assert_eq!(page.pixels, (255, 330));

    let decoder = png::Decoder::new(std::io::Cursor::new(page.png.clone()));
    let mut reader = decoder.read_info().unwrap();
    // oracle: the XPS Viewbox counts the image's pixels at 96 pixels per inch, 3780 per meter.
    let dims = reader.info().pixel_dims.unwrap();
    assert_eq!((dims.xppu, dims.yppu, dims.unit), (3780, 3780, png::Unit::Meter));
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((frame.width, frame.height), (255, 330));
    assert_eq!(frame.color_type, png::ColorType::Rgb);
    let at = |x: usize, y: usize| {
        let start = (y * 255 + x) * 3;
        [pixels[start], pixels[start + 1], pixels[start + 2]]
    };
    // The rectangle spans x 30..113 and, from the top, y 258..300 at 30 pixels per inch.
    assert_eq!(at(60, 280), [255, 0, 0]);
    assert_eq!(at(60, 240), [255, 255, 255]);
    assert_eq!(at(5, 5), [255, 255, 255]);
}

// oracle: a printing failure must not take the page down: a PDF that does not parse is an error.
#[test]
fn render_pdf_refuses_what_is_not_a_pdf() {
    assert!(render_pdf(b"not a pdf".to_vec(), 30.0).is_err());
}

struct Fixture {
    root: PathBuf,
    printers: Printers,
    downloads: Downloads,
    worker: Option<JoinHandle<()>>,
    backend: Box<dyn RdpdrServerBackend>,
    events: UnboundedReceiver<ServerEvent>,
}

impl Fixture {
    fn new(enabled: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from("target").join(format!(
            "print-check-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let (downloads, worker) = Downloads::new(&root, true, download::Limits::default()).unwrap();
        let uploads = Uploads::new(&root, true, upload::Limits::default()).unwrap();
        let printers = Printers::new(enabled, 30.0);
        let mut factory = router(
            ironrdp_browser::upload::runtime::router(downloads.factory(), uploads),
            printers.clone(),
        );
        let (sender, events) = unbounded_channel();
        factory.set_sender(sender);
        let backend = factory.build_backend();
        Self {
            root,
            printers,
            downloads,
            worker: Some(worker),
            backend,
            events,
        }
    }

    /// Announces two XPS printers, the second the default, a printer without XPS and a drive.
    fn announce(&mut self) -> Vec<(u32, bool)> {
        let xps = RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT;
        let devices = vec![
            DeviceAnnounceHeader::new_printer_announce(OTHER_PRINTER, 1, xps, "Driver", "Lobby", &[]),
            DeviceAnnounceHeader::new_printer_announce(
                PRINTER,
                2,
                xps | RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER,
                "Driver",
                "Office",
                &[],
            ),
            DeviceAnnounceHeader::new_printer_announce(PLAIN_PRINTER, 3, 0, "Driver", "Plain", &[]),
        ];
        let mut drives = Devices::new();
        drives.add_drive(DRIVE, "C".to_owned());
        let devices: Vec<_> = devices.into_iter().chain(drives.clone_inner()).collect();
        self.backend.on_client_name("DESK");
        let mut answers = self.backend.on_device_announce(&devices);
        answers.sort_unstable();
        answers
    }

    /// Prints the test PDF on `device`, returning the job's identifier.
    fn print(&self, device: u32) -> u64 {
        let path = self.root.join(format!("job-{device}.pdf"));
        std::fs::write(&path, pdf()).unwrap();
        self.printers.print(device, "Report".to_owned(), path)
    }

    /// The next request, waiting for the job to render.
    fn request(&mut self) -> RdpdrServerMessage {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.events.try_recv() {
                Ok(ServerEvent::Rdpdr(request)) => return request,
                Ok(other) => panic!("expected an RDPDR request, got {other:?}"),
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => panic!("no request came"),
            }
        }
    }

    fn no_request(&mut self) {
        assert!(self.events.try_recv().is_err(), "no request is due");
    }

    /// Expects the job's open on `device` and answers it with `status` and file 9.
    fn created(&mut self, device: u32, status: NtStatus) {
        assert!(matches!(
            self.request(),
            RdpdrServerMessage::Create { device_id, .. } if device_id == device
        ));
        self.backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: reply(device, status),
                file_id: 9,
                information: Information::empty(),
            })
            .unwrap();
    }

    /// Answers every write on `device` in full until the close, returning the data written.
    fn written(&mut self, device: u32) -> Vec<u8> {
        let mut document = Vec::new();
        loop {
            match self.request() {
                RdpdrServerMessage::Write {
                    device_id,
                    file_id,
                    data,
                    offset,
                } => {
                    assert_eq!((device_id, file_id), (device, 9));
                    assert_eq!(offset, document.len() as u64);
                    document.extend_from_slice(&data);
                    self.backend
                        .on_write_complete(&DeviceWriteResponse {
                            device_io_reply: reply(device, NtStatus::SUCCESS),
                            length: u32::try_from(data.len()).unwrap(),
                        })
                        .unwrap();
                }
                RdpdrServerMessage::Close { device_id, file_id } => {
                    assert_eq!((device_id, file_id), (device, 9));
                    return document;
                }
                other => panic!("expected a write or the close, got {other:?}"),
            }
        }
    }

    fn closed(&mut self, device: u32) {
        self.backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: reply(device, NtStatus::SUCCESS),
            })
            .unwrap();
    }

    /// The outcomes of finished jobs, waiting for a job that fails before it is queued.
    fn outcomes(&self) -> Vec<Outcome> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let outcomes = self.printers.poll();
            if !outcomes.is_empty() || deadline <= Instant::now() {
                return outcomes;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.downloads.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn reply(device_id: u32, io_status: NtStatus) -> DeviceIoResponse {
    DeviceIoResponse {
        device_id,
        completion_id: 0,
        io_status,
    }
}

/// Whether the backend advertises the printer capability, which invites a client to announce its printers.
fn invites_printers(fixture: &Fixture) -> bool {
    CoreCapability::new_response(fixture.backend.capabilities().clone_inner()).supports_printer()
}

// oracle: MS-RDPEPC 3.1.1.2: only a printer announced with RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT takes XPS data;
// the printer capability is what invites a client to announce its printers (MS-RDPEFS 2.2.2.7).
// mutant: taking a printer without XPS, taking printers while printing is off, or not inviting printers.
#[test]
fn printing_takes_only_xps_printers_and_only_when_enabled() {
    let mut fixture = Fixture::new(true);
    assert!(invites_printers(&fixture));
    assert_eq!(
        fixture.announce(),
        [
            (PRINTER, true),
            (OTHER_PRINTER, true),
            (PLAIN_PRINTER, false),
            (DRIVE, true)
        ]
    );
    let names: Vec<String> = fixture
        .printers
        .printers()
        .into_iter()
        .map(|printer| printer.name)
        .collect();
    assert_eq!(names, ["Office", "Lobby"]);

    let mut disabled = Fixture::new(false);
    assert!(!invites_printers(&disabled));
    assert_eq!(
        disabled.announce(),
        [
            (PRINTER, false),
            (OTHER_PRINTER, false),
            (PLAIN_PRINTER, false),
            (DRIVE, true)
        ]
    );
    assert!(disabled.printers.printers().is_empty());
}

// oracle: MS-RDPEPC 3.2.5.1.7 to 3.2.5.1.9: a job is a create, writes of its data, and a close that ends it.
// mutant: skipping or repeating data, closing before the last write is confirmed, or reporting success early.
#[test]
fn a_print_job_sends_the_xps_document_between_create_and_close() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    let job = fixture.print(PRINTER);
    fixture.created(PRINTER, NtStatus::SUCCESS);
    let document = fixture.written(PRINTER);
    assert!(fixture.printers.poll().is_empty(), "the job ends with its close");
    fixture.closed(PRINTER);
    fixture.no_request();
    assert_eq!(
        fixture.outcomes(),
        [Outcome {
            job,
            printer: "Office".to_owned(),
            title: "Report".to_owned(),
            result: Ok(()),
        }]
    );
    // The document is the XPS package of the page: a ZIP whose first item is its content types.
    assert_eq!(&document[..4], b"PK\x03\x04");
    assert_eq!(&document[30..49], b"[Content_Types].xml");
    assert!(
        document
            .windows(b"Documents/1/Resources/Images/1.png".len())
            .any(|name| name == b"Documents/1/Resources/Images/1.png")
    );
    assert!(!fixture.root.join("job-3.pdf").exists(), "the job's PDF is deleted");
}

// oracle: MS-RDPEPC 2.2.2.10: a create that fails leaves no file to write to or close.
// mutant: writing to a job the client refused, or reporting it printed.
#[test]
fn a_refused_job_fails_without_writing() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    fixture.print(PRINTER);
    fixture.created(PRINTER, NtStatus::ACCESS_DENIED);
    fixture.no_request();
    let outcomes = fixture.outcomes();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, Err("The printer refused the job.".to_owned()));
}

// oracle: MS-RDPEPC 2.2.2.12: the write response's Length is the bytes written; fewer than sent ends the job, whose
// open file is still closed.
// mutant: going on after a short write, or leaving the client's file open.
#[test]
fn a_short_write_closes_the_job_and_fails_it() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    fixture.print(PRINTER);
    fixture.created(PRINTER, NtStatus::SUCCESS);
    let RdpdrServerMessage::Write { data, .. } = fixture.request() else {
        panic!("expected a write");
    };
    fixture
        .backend
        .on_write_complete(&DeviceWriteResponse {
            device_io_reply: reply(PRINTER, NtStatus::SUCCESS),
            length: u32::try_from(data.len() - 1).unwrap(),
        })
        .unwrap();
    assert!(matches!(
        fixture.request(),
        RdpdrServerMessage::Close {
            device_id: PRINTER,
            file_id: 9
        }
    ));
    fixture.closed(PRINTER);
    let outcomes = fixture.outcomes();
    assert_eq!(
        outcomes[0].result,
        Err("The printer stopped taking the job.".to_owned())
    );
}

// oracle: MS-RDPEFS 3.1.5.2: a removed device takes its open files with it, so nothing more is sent for them.
// mutant: writing to or closing a removed printer's job, or never ending it.
#[test]
fn removing_the_printer_ends_its_job() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    fixture.print(PRINTER);
    fixture.created(PRINTER, NtStatus::SUCCESS);
    let RdpdrServerMessage::Write { .. } = fixture.request() else {
        panic!("expected a write");
    };
    fixture.backend.try_on_device_remove(&[PRINTER]).unwrap();
    fixture.no_request();
    let outcomes = fixture.outcomes();
    assert_eq!(outcomes[0].result, Err("The printer was disconnected.".to_owned()));
    let names: Vec<String> = fixture
        .printers
        .printers()
        .into_iter()
        .map(|printer| printer.name)
        .collect();
    assert_eq!(names, ["Lobby"]);
}

// oracle: jobs share the one channel: a second job waits until the first one's close completes.
// mutant: interleaving two jobs' requests.
#[test]
fn jobs_go_to_the_client_one_after_another() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    fixture.print(PRINTER);
    fixture.created(PRINTER, NtStatus::SUCCESS);
    let second = fixture.print(OTHER_PRINTER);
    fixture.written(PRINTER);
    // Give the second job time to render: it must still wait for the first one's close.
    std::thread::sleep(Duration::from_millis(500));
    fixture.no_request();
    fixture.closed(PRINTER);
    fixture.created(OTHER_PRINTER, NtStatus::SUCCESS);
    fixture.written(OTHER_PRINTER);
    fixture.closed(OTHER_PRINTER);
    let outcomes = fixture.outcomes();
    let finished: Vec<(u64, bool)> = outcomes
        .iter()
        .map(|outcome| (outcome.job, outcome.result.is_ok()))
        .collect();
    assert_eq!(finished.last(), Some(&(second, true)));
}

// oracle: the browser renders a job before it reaches the client; a printer gone by then fails the job.
// mutant: queuing a job for a printer the client no longer redirects.
#[test]
fn a_job_for_an_unknown_printer_fails() {
    let mut fixture = Fixture::new(true);
    fixture.announce();
    fixture.print(42);
    fixture.no_request();
    let outcomes = fixture.outcomes();
    assert_eq!(outcomes[0].result, Err("The printer was disconnected.".to_owned()));
}
