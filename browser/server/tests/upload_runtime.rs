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

impl Fixture {
    /// Expects the creation of the client file `path`, replacing one only when `replace`, and opens it as `file_id`,
    /// or answers `status` without a handle.
    fn created(&mut self, path: &str, replace: bool, status: NtStatus, file_id: u32) {
        let RdpdrServerMessage::Create {
            device_id,
            path: requested,
            desired_access,
            create_disposition,
            create_options,
        } = self.request()
        else {
            panic!("expected a create");
        };
        assert_eq!((device_id, requested.as_str()), (DRIVE, path));
        let disposition = if replace {
            CreateDisposition::FILE_OVERWRITE_IF
        } else {
            CreateDisposition::FILE_CREATE
        };
        assert_eq!(create_disposition, disposition);
        assert!(desired_access.contains(DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE));
        // oracle: a save writes its file only, and never reads or deletes what the client has.
        assert!(!desired_access.intersects(
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY | DesiredAccess::DELETE | DesiredAccess::GENERIC_ALL
        ));
        assert!(create_options.contains(CreateOptions::FILE_NON_DIRECTORY_FILE));
        self.backend
            .on_create_complete(&DeviceCreateResponse {
                device_io_reply: header(status),
                file_id,
                information: Information::empty(),
            })
            .unwrap();
    }

    /// Expects a write of `length` bytes at `offset` to file 11, and answers that it wrote them.
    fn wrote(&mut self, offset: u64, length: usize) -> Vec<u8> {
        let RdpdrServerMessage::Write {
            device_id,
            file_id,
            data,
            offset: requested,
        } = self.request()
        else {
            panic!("expected a write");
        };
        assert_eq!((device_id, file_id, requested, data.len()), (DRIVE, 11, offset, length));
        self.backend
            .on_write_complete(&DeviceWriteResponse {
                device_io_reply: header(NtStatus::SUCCESS),
                length: u32::try_from(length).unwrap(),
            })
            .unwrap();
        data
    }

    /// A file of `data` to save.
    fn source(&self, data: &[u8]) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = self.root.join(format!("save-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&path, data).unwrap();
        path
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

#[test]
fn folder_uploads_copy_every_folder_under_the_folder_name() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    let job = fixture.uploads.upload_folder(DRIVE, vec!["Docs".to_owned()], "Docs");
    fixture.opened("\\Docs", true, 5);
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("sub", FileAttributes::FILE_ATTRIBUTE_DIRECTORY, 0)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("empty", FileAttributes::FILE_ATTRIBUTE_DIRECTORY, 0)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("a.txt", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 3)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("thumbs.db", FileAttributes::FILE_ATTRIBUTE_HIDDEN, 9)),
    );
    fixture.listed(NtStatus::NO_MORE_FILES, None);
    fixture.closed(5);
    // oracle: folders are listed in the order found, each from its own path.
    fixture.opened("\\Docs\\sub", true, 5);
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("b.txt", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 2)),
    );
    fixture.listed(NtStatus::NO_MORE_FILES, None);
    fixture.closed(5);
    fixture.opened("\\Docs\\empty", true, 5);
    fixture.listed(NtStatus::NO_MORE_FILES, None);
    fixture.closed(5);
    assert_eq!(
        fixture.uploads.progress(),
        Some((0, 5)),
        "copying starts once the folder is read"
    );
    fixture.opened("\\Docs\\a.txt", false, 9);
    fixture.read(0, NtStatus::SUCCESS, b"abc");
    fixture.read(3, NtStatus::END_OF_FILE, b"");
    fixture.closed(9);
    fixture.opened("\\Docs\\sub\\b.txt", false, 9);
    fixture.read(0, NtStatus::SUCCESS, b"de");
    fixture.read(2, NtStatus::END_OF_FILE, b"");
    fixture.closed(9);
    fixture.no_request();
    let outcomes = fixture.uploads.poll();
    let [
        Outcome::Uploaded {
            job: done,
            result: Ok(paths),
        },
    ] = outcomes.as_slice()
    else {
        panic!("expected a folder upload, got {outcomes:?}");
    };
    assert_eq!(*done, job);
    // mutant: giving the page the files would lose their folders, which it sees through relative paths.
    let [folder] = paths.as_slice() else {
        panic!("expected the folder, got {paths:?}");
    };
    assert_eq!(folder.file_name().unwrap(), "Docs");
    assert_eq!(std::fs::read(folder.join("a.txt")).unwrap(), b"abc");
    assert_eq!(std::fs::read(folder.join("sub").join("b.txt")).unwrap(), b"de");
    assert!(folder.join("empty").is_dir());
    assert!(!folder.join("thumbs.db").exists());
}

#[test]
fn folder_uploads_over_the_limits_stop_while_reading() {
    let mut fixture = Fixture::new(Limits {
        file_bytes: 10,
        session_bytes: 10,
        files: 2,
    });
    fixture.announce();
    let job = fixture.uploads.upload_folder(DRIVE, Vec::new(), "C");
    fixture.opened("", true, 5);
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("a", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 1)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("b", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 1)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("c", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 1)),
    );
    // oracle: the third file is over the limit, so the folder closes without reading further or copying.
    // mutant: checking the limits only after the walk would read every folder of a huge tree first.
    fixture.closed(5);
    fixture.no_request();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Uploaded {
            job,
            result: Err("The folder holds more than 2 files.".to_owned())
        }]
    );

    let job = fixture.uploads.upload_folder(DRIVE, Vec::new(), "C");
    fixture.opened("", true, 5);
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("a", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 6)),
    );
    fixture.listed(
        NtStatus::SUCCESS,
        Some(("b", FileAttributes::FILE_ATTRIBUTE_ARCHIVE, 6)),
    );
    fixture.closed(5);
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Uploaded {
            job,
            result: Err("The folder is larger than this session's upload limit allows.".to_owned())
        }]
    );
}

#[test]
fn saves_write_the_file_in_chunks_then_close_it() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    let data: Vec<u8> = (0..70 * 1024).map(|index| (index % 251) as u8).collect();
    let source = fixture.source(&data);
    let job = fixture
        .uploads
        .save(DRIVE, vec!["Docs".to_owned(), "out.bin".to_owned()], false, &source);
    fixture.created("\\Docs\\out.bin", false, NtStatus::SUCCESS, 11);
    let mut written = fixture.wrote(0, 64 * 1024);
    assert_eq!(fixture.uploads.save_progress(), Some((job, 64 * 1024, 70 * 1024)));
    written.extend(fixture.wrote(64 * 1024, 6 * 1024));
    assert_eq!(written, data);
    // oracle: the save ends only once the client closed the file.
    // mutant: reporting the save once written would let the user unplug the drive before the client flushed it.
    assert!(fixture.uploads.poll().is_empty());
    fixture.closed(11);
    fixture.no_request();
    assert_eq!(fixture.uploads.poll(), [Outcome::Saved { job, result: Ok(()) }]);

    // An empty file is created and closed; replacing was chosen, so an existing one is overwritten.
    let source = fixture.source(b"");
    let job = fixture.uploads.save(DRIVE, vec!["empty".to_owned()], true, &source);
    fixture.created("\\empty", true, NtStatus::SUCCESS, 11);
    fixture.closed(11);
    assert_eq!(fixture.uploads.poll(), [Outcome::Saved { job, result: Ok(()) }]);
}

#[test]
fn saves_fail_on_existing_names_and_outlast_the_chooser() {
    let mut fixture = Fixture::new(Limits::default());
    fixture.announce();
    let source = fixture.source(b"hello");
    let job = fixture
        .uploads
        .save(DRIVE, vec!["taken.txt".to_owned()], false, &source);
    fixture.created("\\taken.txt", false, NtStatus::OBJECT_NAME_COLLISION, 0);
    fixture.no_request();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Saved {
            job,
            result: Err("taken.txt already exists.".to_owned())
        }]
    );

    let job = fixture.uploads.save(DRIVE, vec!["a.txt".to_owned()], false, &source);
    fixture.created("\\a.txt", false, NtStatus::SUCCESS, 11);
    let RdpdrServerMessage::Write { .. } = fixture.request() else {
        panic!("expected a write");
    };
    // The chooser lists a folder while the write runs; its request goes first once the write completes.
    let list = fixture.uploads.list(DRIVE, Vec::new());
    fixture.no_request();
    fixture
        .backend
        .on_write_complete(&DeviceWriteResponse {
            device_io_reply: header(NtStatus::SUCCESS),
            length: 5,
        })
        .unwrap();
    let RdpdrServerMessage::Create { path, .. } = fixture.request() else {
        panic!("expected the chooser's open before the save's close");
    };
    assert_eq!(path, "");
    // mutant: cancelling the chooser's job would end the save too.
    fixture.uploads.cancel();
    fixture
        .backend
        .on_create_complete(&DeviceCreateResponse {
            device_io_reply: header(NtStatus::SUCCESS),
            file_id: 5,
            information: Information::empty(),
        })
        .unwrap();
    fixture.closed(5);
    fixture.closed(11);
    fixture.no_request();
    assert_eq!(fixture.uploads.poll(), [Outcome::Saved { job, result: Ok(()) }]);
    assert_ne!(list, job);

    let job = fixture.uploads.save(DRIVE, vec!["b.txt".to_owned()], false, &source);
    fixture.created("\\b.txt", false, NtStatus::SUCCESS, 11);
    let RdpdrServerMessage::Write { .. } = fixture.request() else {
        panic!("expected a write");
    };
    fixture.uploads.disconnected();
    assert_eq!(
        fixture.uploads.poll(),
        [Outcome::Saved {
            job,
            result: Err("The client disconnected.".to_owned())
        }]
    );
}
