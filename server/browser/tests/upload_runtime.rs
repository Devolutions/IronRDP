#![cfg(feature = "runtime")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

use ironrdp_browser::download::{self, runtime::Downloads};
use ironrdp_browser::files::{Drive, Entry, Pick};
use ironrdp_browser::upload::Limits;
use ironrdp_browser::upload::runtime::{Outcome, Uploads, router};
use ironrdp_rdpdr::pdu::efs::*;
use ironrdp_server::{RdpdrServerBackend, RdpdrServerMessage, ServerEvent};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const DRIVE: u32 = 7;
const DOWNLOAD_DRIVE: u32 = 42;

struct Fixture {
    root: PathBuf,
    uploads: Uploads,
    downloads: Downloads,
    worker: Option<JoinHandle<()>>,
    backend: Box<dyn RdpdrServerBackend>,
    events: UnboundedReceiver<ServerEvent>,
}

impl Fixture {
    fn new(limits: Limits) -> Self {
        Self::with_enabled(limits, true)
    }

    fn with_enabled(limits: Limits, enabled: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from("target").join(format!(
            "upload-check-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let (downloads, worker) = Downloads::new(&root, true, download::Limits::default()).unwrap();
        let uploads = Uploads::new(&root, enabled, limits).unwrap();
        let mut factory = router(downloads.factory(), uploads.clone());
        let (sender, events) = unbounded_channel();
        factory.set_sender(sender);
        let backend = factory.build_backend();
        Self {
            root,
            uploads,
            downloads,
            worker: Some(worker),
            backend,
            events,
        }
    }

    /// Announces the download drive and a client drive, returning what the server answered.
    fn announce(&mut self) -> Vec<(u32, bool)> {
        let mut devices = Devices::new();
        devices.add_drive(DOWNLOAD_DRIVE, "DL".to_owned());
        devices.add_drive(DRIVE, "C".to_owned());
        self.backend.on_client_name("DESK");
        self.backend.on_device_announce(&devices.clone_inner())
    }

    fn request(&mut self) -> RdpdrServerMessage {
        match self.events.try_recv() {
            Ok(ServerEvent::Rdpdr(request)) => request,
            other => panic!("expected an RDPDR request, got {other:?}"),
        }
    }

    fn no_request(&mut self) {
        assert!(self.events.try_recv().is_err(), "no request is due");
    }

    /// Expects the open of `path` as a folder or file, and opens it as `file_id`.
    fn opened(&mut self, path: &str, directory: bool, file_id: u32) {
        let RdpdrServerMessage::Create {
            device_id,
            path: requested,
            desired_access,
            create_disposition,
            create_options,
        } = self.request()
        else {
            panic!("expected an open");
        };
        assert_eq!((device_id, requested.as_str()), (DRIVE, path));
        // oracle: uploads only ever read the client's files, and never create one.
        assert_eq!(create_disposition, CreateDisposition::FILE_OPEN);
        assert!(!desired_access.intersects(
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                | DesiredAccess::FILE_WRITE_ATTRIBUTES
                | DesiredAccess::DELETE
                | DesiredAccess::GENERIC_WRITE
                | DesiredAccess::GENERIC_ALL
        ));
        let kind = if directory {
            CreateOptions::FILE_DIRECTORY_FILE
        } else {
            CreateOptions::FILE_NON_DIRECTORY_FILE
        };
        assert!(create_options.contains(kind));
        self.backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(NtStatus::SUCCESS),
                file_id,
                information: Information::empty(),
            })
            .unwrap();
    }

    fn listed(&mut self, status: NtStatus, entry: Option<(&str, FileAttributes, i64)>) {
        assert!(matches!(
            self.request(),
            RdpdrServerMessage::QueryDirectory {
                device_id: DRIVE,
                file_id: 5,
                ..
            }
        ));
        self.backend
            .on_query_directory_complete(&ClientDriveQueryDirectoryResponse {
                device_io_reply: header(status),
                buffer: entry.map(|(name, attributes, size)| {
                    FileInformationClass::Directory(FileDirectoryInformation {
                        next_entry_offset: 0,
                        file_index: 0,
                        creation_time: 0,
                        last_access_time: 0,
                        last_write_time: 0,
                        change_time: 0,
                        end_of_file: size,
                        allocation_size: size,
                        file_attributes: attributes,
                        file_name: name.to_owned(),
                    })
                }),
            })
            .unwrap();
    }

    /// Expects a read at `offset` and answers it with `data`, or with `status` and nothing.
    fn read(&mut self, offset: u64, status: NtStatus, data: &[u8]) {
        let RdpdrServerMessage::Read {
            device_id,
            file_id,
            offset: requested,
            ..
        } = self.request()
        else {
            panic!("expected a read");
        };
        assert_eq!((device_id, file_id, requested), (DRIVE, 9, offset));
        self.backend
            .on_read_complete(&DeviceReadResponse {
                device_io_reply: header(status),
                read_data: data.to_vec(),
            })
            .unwrap();
    }

    fn closed(&mut self, expected: u32) {
        let RdpdrServerMessage::Close { device_id, file_id } = self.request() else {
            panic!("expected a close");
        };
        assert_eq!((device_id, file_id), (DRIVE, expected));
        self.backend
            .on_close_complete(&DeviceCloseResponse {
                device_io_response: header(NtStatus::SUCCESS),
            })
            .unwrap();
    }

    fn upload(&self, size: u64) -> u64 {
        self.uploads.upload(vec![Pick {
            drive: DRIVE,
            path: vec!["Docs".to_owned(), "a b.txt".to_owned()],
            size,
        }])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.downloads.stop();
        self.worker.take().unwrap().join().unwrap();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn header(status: NtStatus) -> DeviceIoResponse {
    DeviceIoResponse {
        device_id: DRIVE,
        completion_id: 0,
        io_status: status,
    }
}

#[test]
fn the_download_drive_goes_to_downloads_and_other_drives_to_uploads() {
    let mut fixture = Fixture::new(Limits::default());
    assert_eq!(fixture.announce(), [(DOWNLOAD_DRIVE, true), (DRIVE, true)]);
    assert_eq!(
        fixture.uploads.drives(),
        [Drive {
            id: DRIVE,
            name: "C".to_owned()
        }]
    );
    assert_eq!(fixture.uploads.client_name(), "DESK");
    assert!(fixture.downloads.available().is_ok());

    // mutant: taking drives with uploads off would expose them anyway.
    let mut disabled = Fixture::with_enabled(Limits::default(), false);
    assert_eq!(disabled.announce(), [(DOWNLOAD_DRIVE, true), (DRIVE, false)]);
    assert!(disabled.uploads.drives().is_empty());
}

#[test]
fn listing_queries_until_no_more_files_then_closes_the_folder() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    let job = fixture.uploads.list(DRIVE, vec!["Users".to_owned()]);
    fixture.opened("\\Users", true, 5);
    let RdpdrServerMessage::QueryDirectory {
        path, initial_query, ..
    } = fixture.request()
    else {
        panic!("expected a folder query");
    };
    assert_eq!((path.as_str(), initial_query), ("\\Users\\*", true));
    fixture
        .backend
        .on_query_directory_complete(&ClientDriveQueryDirectoryResponse {
            device_io_reply: header(NtStatus::SUCCESS),
            buffer: Some(FileInformationClass::Directory(FileDirectoryInformation {
                next_entry_offset: 0,
                file_index: 0,
                creation_time: 0,
                last_access_time: 0,
                last_write_time: 0,
                change_time: 0,
                end_of_file: 0,
                allocation_size: 0,
                file_attributes: FileAttributes::FILE_ATTRIBUTE_DIRECTORY,
                file_name: ".".to_owned(),
            })),
        })
        .unwrap();
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("Docs", FileAttributes::FILE_ATTRIBUTE_DIRECTORY, 0)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("a.txt", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 10)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("desktop.ini", FileAttributes::FILE_ATTRIBUTE_HIDDEN, 1)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("..\\up", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 1)),
    );
    assert!(
        fixture.uploads.poll().is_empty(),
        "the listing waits for the end of the folder"
    );
    fixture.listed(NtStatus::NO_MORE_FILES, None);
    // oracle: the folder closes before the listing is reported.
    assert!(fixture.uploads.poll().is_empty());
    fixture.closed(5);
    fixture.no_request();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Listed {
            job,
            result: Ok((
                vec![
                    Entry {
                        name: "Docs".to_owned(),
                        directory: true,
                        size: 0
                    },
                    Entry {
                        name: "a.txt".to_owned(),
                        directory: false,
                        size: 10
                    },
                ],
                false
            ))
        }]
    );
}

#[test]
fn uploads_read_to_the_end_of_file_and_stage_a_copy() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    // The listing saw three bytes; the file has grown since.
    let job = fixture.upload(3);
    fixture.opened("\\Docs\\a b.txt", false, 9);
    fixture.read(0, NtStatus::SUCCESS, b"hel");
    assert_eq!(fixture.uploads.progress(), Some((3, 3)));
    // mutant: stopping at the listed size would miss what was appended since the listing.
    fixture.read(3, NtStatus::SUCCESS, b"lo");
    fixture.read(5, NtStatus::END_OF_FILE, b"");
    fixture.closed(9);
    let outcomes = fixture.uploads.poll();
    let [
        Outcome::Uploaded {
            job: done,
            result: Ok(paths),
        },
    ] = outcomes.as_slice()
    else {
        panic!("expected an upload, got {outcomes:?}");
    };
    assert_eq!(*done, job);
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].file_name().unwrap(), "a b.txt");
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"hello");

    // oracle: what the client sent stays only while it is connected.
    fixture.uploads.disconnected();
    assert!(!paths[0].exists());
    assert!(fixture.uploads.drives().is_empty());
}

#[test]
fn cancelling_closes_the_open_file_and_discards_the_copy() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    fixture.upload(5);
    fixture.opened("\\Docs\\a b.txt", false, 9);
    let RdpdrServerMessage::Read { .. } = fixture.request() else {
        panic!("expected a read");
    };
    fixture.uploads.cancel();
    // The read already sent still completes before the file closes.
    fixture.no_request();
    fixture
        .backend
        .on_read_complete(&DeviceReadResponse {
            device_io_reply: header(NtStatus::SUCCESS),
            read_data: b"hel".to_vec(),
        })
        .unwrap();
    fixture.closed(9);
    fixture.no_request();
    assert!(fixture.uploads.poll().is_empty());
    let staged = std::fs::read_dir(fixture.root.join("uploads")).unwrap().count();
    assert_eq!(staged, 0, "the partial copy is deleted");
}

#[test]
fn files_over_the_limit_fail_and_still_close() {
    let mut fixture = Fixture::new(Limits {
        file_bytes: 4,
        session_bytes: 4,
        files: 1,
    });
    fixture.announce();
    let job = fixture.upload(5);
    fixture.opened("\\Docs\\a b.txt", false, 9);
    fixture.read(0, NtStatus::SUCCESS, b"hello");
    fixture.closed(9);
    let outcomes = fixture.uploads.poll();
    let [
        Outcome::Uploaded {
            job: done,
            result: Err(error),
        },
    ] = outcomes.as_slice()
    else {
        panic!("expected a failed upload, got {outcomes:?}");
    };
    assert_eq!(*done, job);
    assert!(error.contains("larger than"), "{error}");

    let too_many = fixture.uploads.upload(vec![
        Pick {
            drive: DRIVE,
            path: vec!["a".to_owned()],
            size: 1,
        };
        2
    ]);
    fixture.no_request();
    assert!(matches!(
        fixture.uploads.poll().as_slice(),
        [Outcome::Uploaded { job, result: Err(_) }] if *job == too_many
    ));
}

#[test]
fn client_errors_and_removed_drives_end_the_job() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    let job = fixture.uploads.list(DRIVE, vec!["Secret".to_owned()]);
    let RdpdrServerMessage::Create { .. } = fixture.request() else {
        panic!("expected an open");
    };
    fixture
        .backend
        .on_create_complete(&DeviceCreateResponse {
            device_io_reply: header(NtStatus::ACCESS_DENIED),
            file_id: 0,
            information: Information::empty(),
        })
        .unwrap();
    fixture.no_request();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Listed {
            job,
            result: Err("Access is denied.".to_owned())
        }]
    );

    let job = fixture.upload(5);
    fixture.opened("\\Docs\\a b.txt", false, 9);
    let RdpdrServerMessage::Read { .. } = fixture.request() else {
        panic!("expected a read");
    };
    fixture.backend.on_device_remove(&[DRIVE]);
    fixture.no_request();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Uploaded {
            job,
            result: Err("The drive was disconnected.".to_owned())
        }]
    );
    assert!(fixture.uploads.drives().is_empty());
    // The download drive stays.
    assert!(fixture.downloads.available().is_ok());
}
