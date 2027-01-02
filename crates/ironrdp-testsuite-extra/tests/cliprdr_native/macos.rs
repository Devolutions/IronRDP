use core::time::Duration;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp_cliprdr::pdu::{
    Capabilities, ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    ClipboardPdu, ClipboardProtocolVersion, FileContentsFlags, FileContentsRequest, FileDescriptor, FormatDataRequest,
    LockDataId,
};
use ironrdp_cliprdr::{CliprdrClient, CliprdrState};
use ironrdp_cliprdr_native::macos_test_support::ClipboardHarness;
use ironrdp_cliprdr_native::{ClipboardSyncPolicy, StubClipboard};
use ironrdp_svc::SvcProcessor as _;
use ironrdp_viewer::app::test_clipboard_deadline;

const FILE_LIMIT: usize = 1000;

#[derive(Debug)]
struct TestProxy(Sender<ClipboardMessage>);

impl ClipboardMessageProxy for TestProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        self.0.send(message).expect("record clipboard message");
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("macos-clipboard-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).expect("create test directory");
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn clipboard() -> (ClipboardHarness, Receiver<ClipboardMessage>) {
    let (messages_tx, messages) = mpsc::channel();
    (ClipboardHarness::new(TestProxy(messages_tx)), messages)
}

fn send_remote_file_list_copy(clipboard: &mut ClipboardHarness) {
    let file_list_format = ClipboardFormat::new(ClipboardFormatId::new(0xC000))
        .with_name(ClipboardFormatName::new("FileGroupDescriptorW"));
    clipboard.handle_remote_copy(vec![file_list_format]);
}

fn poll_file_request(clipboard: &mut ClipboardHarness, messages: &Receiver<ClipboardMessage>) -> FileContentsRequest {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        clipboard.poll();
        if let Ok(ClipboardMessage::SendFileContentsRequest(request)) = messages.try_recv() {
            return request;
        }
        assert!(Instant::now() < deadline, "timed out waiting for lazy file request");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn idle_clipboard_keeps_a_slow_poll_and_active_work_uses_a_short_poll() {
    // oracle: mutant stopping idle clipboard polls.
    let (mut clipboard, _) = clipboard();
    let now = Instant::now();
    assert!(!clipboard.needs_poll());
    let idle = test_clipboard_deadline(now, clipboard.needs_poll(), None);
    assert!(now + Duration::from_millis(10) < idle);
    assert!(idle <= now + Duration::from_secs(1));

    clipboard.replace_offer(&PathBuf::from("placeholder"), 3);
    assert!(clipboard.needs_poll());
    let active = test_clipboard_deadline(now, clipboard.needs_poll(), None);
    assert_eq!(active, now + Duration::from_millis(10));

    let earlier = now + Duration::from_millis(1);
    assert_eq!(test_clipboard_deadline(now, true, Some(earlier)), earlier);
    assert_eq!(test_clipboard_deadline(now, false, Some(earlier)), earlier);
}

#[test]
fn oversized_folder_is_not_silently_truncated() {
    // oracle: mutant silently truncating oversized folder offers.
    let root = TestDir::new("oversized");
    for index in 0..FILE_LIMIT {
        fs::write(root.0.join(index.to_string()), []).expect("create test file");
    }
    let (mut clipboard, messages) = clipboard();
    assert!(clipboard.advertise_files(core::slice::from_ref(&root.0)));
    assert!(matches!(
        messages.try_recv().expect("error message"),
        ClipboardMessage::Error(_)
    ));
    assert!(matches!(
        messages.try_recv().expect("empty format list"),
        ClipboardMessage::SendInitiateCopy(formats) if formats.is_empty()
    ));
}

#[test]
fn folder_at_entry_limit_is_advertised_completely() {
    // oracle: mutant off-by-one error at the entry limit.
    let root = TestDir::new("limit");
    for index in 0..FILE_LIMIT - 1 {
        fs::write(root.0.join(index.to_string()), []).expect("create test file");
    }
    let (mut clipboard, messages) = clipboard();
    assert!(clipboard.advertise_files(core::slice::from_ref(&root.0)));
    assert!(matches!(
        messages.try_recv().expect("file offer"),
        ClipboardMessage::SendInitiateFileCopy(files) if files.len() == FILE_LIMIT
    ));
}

#[test]
fn unknown_lock_does_not_read_current_local_files() {
    // oracle: MS-RDPECLIP 3.1.5.3.2; a lock identifies the retained file stream data.
    let root = TestDir::new("unknown-lock");
    let path = root.0.join("file");
    fs::write(&path, b"current").expect("create file");
    let (mut clipboard, messages) = clipboard();
    assert!(clipboard.advertise_files(&[path]));
    let _ = messages.try_recv().expect("file offer");
    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: Some(123),
    });
    assert!(matches!(
        messages.try_recv().expect("file response"),
        ClipboardMessage::SendFileContentsResponse(response) if response.is_error()
    ));
}

#[test]
fn stale_response_from_previous_offer_does_not_complete_new_download() {
    // oracle: mutant reusing a stream ID for a new offer.
    let root = TestDir::new("stale");
    let old_path = root.0.join("old");
    let new_path = root.0.join("new");
    fs::write(&old_path, [0; 3]).expect("create old placeholder");
    fs::write(&new_path, [0; 3]).expect("create new placeholder");

    let (mut clipboard, messages) = clipboard();
    clipboard.replace_offer(&old_path, 3);
    let _old_result = clipboard.request_read(&old_path);
    let ClipboardMessage::SendFileContentsRequest(old_request) = messages.try_recv().expect("old request") else {
        panic!("expected old file request");
    };

    clipboard.replace_offer(&new_path, 3);
    let result = clipboard.request_read(&new_path);
    let ClipboardMessage::SendFileContentsRequest(new_request) = messages.try_recv().expect("new request") else {
        panic!("expected new file request");
    };
    clipboard.receive_contents(old_request.stream_id, b"old");
    assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
    clipboard.receive_contents(new_request.stream_id, b"new");
    assert!(result.try_recv().expect("download result").is_ok());
    assert_eq!(fs::read(&new_path).expect("read placeholder"), b"new");
}

#[test]
fn exhausted_stream_ids_fail_instead_of_being_reused() {
    // oracle: mutant wrapping the stream ID counter.
    let root = TestDir::new("stream-limit");
    let old_path = root.0.join("old");
    let new_path = root.0.join("new");
    fs::write(&old_path, [0; 3]).expect("create old placeholder");
    fs::write(&new_path, [0; 3]).expect("create new placeholder");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_next_stream_id(u32::MAX);
    clipboard.replace_offer(&old_path, 3);
    let _old_result = clipboard.request_read(&old_path);
    assert!(matches!(
        messages.try_recv().expect("last request"),
        ClipboardMessage::SendFileContentsRequest(request) if request.stream_id == u32::MAX
    ));

    clipboard.replace_offer(&new_path, 3);
    let result = clipboard.request_read(&new_path);
    assert!(result.try_recv().expect("download result").is_err());
    assert!(matches!(messages.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn clear_file_offer_retires_active_offers_while_keeping_locked_snapshots() {
    let root = TestDir::new("clear-file-offer");
    let local_path = root.0.join("local.txt");
    fs::write(&local_path, b"payload").expect("create local file");
    let staging_dir = root.0.join("staging");
    fs::create_dir_all(&staging_dir).expect("create staging directory");
    let placeholder_path = staging_dir.join("remote.txt");
    fs::write(&placeholder_path, [0; 4]).expect("create placeholder");

    let (mut clipboard, messages) = clipboard();
    assert!(clipboard.advertise_files(core::slice::from_ref(&local_path)));
    let _ = messages.try_recv().expect("file offer");
    clipboard.lock_local_files(LockDataId(7));

    clipboard.replace_offer(&placeholder_path, 4);
    let read_result = clipboard.request_read(&placeholder_path);
    let _ = messages.try_recv().expect("lazy file request");
    assert!(clipboard.needs_poll());

    // oracle: mutant leaving active lazy or unlocked local offers servable after clear_file_offer.
    clipboard.clear_file_offer();
    assert!(!clipboard.needs_poll());
    assert!(read_result.try_recv().expect("retired waiter").is_err());

    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("unlocked response"),
        ClipboardMessage::SendFileContentsResponse(response) if response.is_error()
    ));

    // oracle: spec MS-RDPECLIP §3.1.5.3.2
    clipboard.request_local_file(FileContentsRequest {
        stream_id: 2,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: Some(7),
    });
    assert!(matches!(
        messages.try_recv().expect("locked response"),
        ClipboardMessage::SendFileContentsResponse(response) if !response.is_error() && response.data() == b"payload"
    ));
}

#[test]
fn file_offers_require_negotiated_stream_fileclip_capability() {
    // oracle: spec MS-RDPECLIP §2.2.2.1.1.1
    let (mut clipboard, messages) = clipboard();
    assert!(!clipboard.offer_files());
    assert_eq!(
        clipboard.publish_files(vec![FileDescriptor::new("a.txt").with_file_size(1)], None, 0),
        None
    );
    assert!(matches!(messages.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn oversized_folder_clears_previous_local_file_offer() {
    // oracle: mutant leaving stale unlocked files servable after advertising an empty format list on an oversized folder.
    let root = TestDir::new("oversized-clears-previous");
    let valid_path = root.0.join("previous.txt");
    fs::write(&valid_path, b"stale").expect("create previous file");
    let oversized_dir = root.0.join("many");
    fs::create_dir_all(&oversized_dir).expect("create oversized directory");
    for index in 0..FILE_LIMIT {
        fs::write(oversized_dir.join(index.to_string()), []).expect("create test file");
    }

    let (mut clipboard, messages) = clipboard();
    assert!(clipboard.advertise_files(&[valid_path]));
    let _ = messages.try_recv().expect("initial file offer");

    assert!(clipboard.advertise_files(&[oversized_dir]));
    assert!(matches!(
        messages.try_recv().expect("error message"),
        ClipboardMessage::Error(_)
    ));
    assert!(matches!(
        messages.try_recv().expect("empty format list"),
        ClipboardMessage::SendInitiateCopy(formats) if formats.is_empty()
    ));

    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 5,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("stale file response"),
        ClipboardMessage::SendFileContentsResponse(response) if response.is_error()
    ));
}

#[test]
fn publish_files_writes_placeholders_and_returns_new_change_count() {
    // oracle: mutant returning stale change count or skipping pasteboard publication on matching expected count.
    let root = TestDir::new("publish-files-ok");
    let (mut clipboard, _) = clipboard();
    clipboard.set_download_root(&root.0);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(10);

    let published = clipboard.publish_files(vec![FileDescriptor::new("remote.txt").with_file_size(4)], Some(9), 10);
    assert_eq!(published, Some(11));
    assert_eq!(clipboard.pasteboard_change_count(), 11);
    assert_eq!(clipboard.pasteboard_clear_count(), 1);
    let written = clipboard.pasteboard_written_files();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].len(), 1);
    assert_eq!(written[0][0].file_name().and_then(|n| n.to_str()), Some("remote.txt"));
    assert!(clipboard.needs_poll());

    // oracle: mutant leaving published remote placeholders on the pasteboard when clearing a current offer.
    clipboard.clear_file_offer();
    assert_eq!(clipboard.pasteboard_clear_count(), 2);
    assert_eq!(clipboard.pasteboard_change_count(), 12);
    assert!(!clipboard.needs_poll());
}

#[test]
fn publish_files_preserves_existing_offers_when_change_count_is_stale() {
    // oracle: mutant overwriting newer pasteboard contents or clearing active offers on a stale change count.
    let root = TestDir::new("publish-files-stale");
    let local_path = root.0.join("local.txt");
    fs::write(&local_path, b"keep-me").expect("create local file");
    let staging_dir = root.0.join("staging");
    fs::create_dir_all(&staging_dir).expect("create staging directory");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging_dir);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    assert!(clipboard.advertise_files(core::slice::from_ref(&local_path)));
    let _ = messages.try_recv().expect("local file offer");
    clipboard.set_pasteboard_change_count(11);

    let published = clipboard.publish_files(vec![FileDescriptor::new("remote.txt").with_file_size(4)], None, 10);
    assert_eq!(published, None);
    assert_eq!(clipboard.pasteboard_clear_count(), 0);
    assert!(clipboard.pasteboard_written_files().is_empty());

    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("local file response"),
        ClipboardMessage::SendFileContentsResponse(response) if !response.is_error() && response.data() == b"keep-me"
    ));
}

#[test]
fn publish_files_aborts_when_pasteboard_changes_during_preparation() {
    // oracle: mutant clearing the pasteboard when changeCount advances between start and publication.
    let root = TestDir::new("publish-files-mid-prep");
    let (mut clipboard, _) = clipboard();
    clipboard.set_download_root(&root.0);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.queue_pasteboard_change_counts(&[10, 11]);

    let published = clipboard.publish_files(vec![FileDescriptor::new("remote.txt").with_file_size(4)], None, 10);
    assert_eq!(published, None);
    assert_eq!(clipboard.pasteboard_clear_count(), 0);
    assert!(clipboard.pasteboard_written_files().is_empty());
    assert!(!clipboard.needs_poll());
}

#[test]
fn remote_file_list_publishes_when_pasteboard_is_unchanged() {
    // oracle: mutant rejecting a valid built-in RemoteFileList when the pasteboard did not change.
    let root = TestDir::new("remote-file-list-ok");
    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&root.0);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(20);
    clipboard.set_ready();

    send_remote_file_list_copy(&mut clipboard);
    assert!(matches!(
        messages.try_recv().expect("paste request"),
        ClipboardMessage::SendInitiatePaste(_)
    ));

    clipboard.handle_remote_file_list(vec![FileDescriptor::new("remote.txt").with_file_size(4)], Some(5));
    let written = clipboard.pasteboard_written_files();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].len(), 1);
    assert_eq!(written[0][0].file_name().and_then(|n| n.to_str()), Some("remote.txt"));
    assert!(clipboard.needs_poll());
}

#[test]
fn remote_file_list_drops_delayed_response_after_local_pasteboard_change() {
    // oracle: mutant publishing a delayed RemoteFileList over a newer local pasteboard copy.
    let root = TestDir::new("remote-file-list-guard");
    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&root.0);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(20);
    clipboard.set_ready();

    send_remote_file_list_copy(&mut clipboard);
    assert!(matches!(
        messages.try_recv().expect("paste request"),
        ClipboardMessage::SendInitiatePaste(_)
    ));
    // Remote copy cleared the pasteboard once (20 -> 21).
    assert_eq!(clipboard.pasteboard_change_count(), 21);
    assert_eq!(clipboard.pasteboard_clear_count(), 1);

    // Another local copy occurs before RemoteFileList arrives (21 -> 22).
    clipboard.set_pasteboard_change_count(22);
    clipboard.handle_remote_file_list(vec![FileDescriptor::new("delayed.txt").with_file_size(4)], None);
    assert_eq!(clipboard.pasteboard_clear_count(), 1);
    assert!(clipboard.pasteboard_written_files().is_empty());
    assert!(!clipboard.needs_poll());
}

#[test]
fn remote_file_list_drops_response_after_poll_advertises_local_files() {
    // oracle: mutant overwriting local files advertised by poll_pasteboard when a delayed RemoteFileList arrives later.
    let root = TestDir::new("remote-file-list-after-poll");
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let local_file = root.0.join("local.txt");
    fs::write(&local_file, b"local").expect("create local file");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(30);
    clipboard.set_ready();

    send_remote_file_list_copy(&mut clipboard);
    let _ = messages.try_recv().expect("paste request");

    clipboard.set_pasteboard_files(vec![local_file]);
    clipboard.set_pasteboard_change_count(32);
    clipboard.poll_pasteboard();
    assert!(matches!(
        messages.try_recv().expect("local file offer"),
        ClipboardMessage::SendInitiateFileCopy(files) if files.len() == 1
    ));

    // A delayed RemoteFileList arrives after poll_pasteboard already advertised the local copy.
    clipboard.handle_remote_file_list(vec![FileDescriptor::new("delayed.txt").with_file_size(4)], None);
    assert!(clipboard.pasteboard_written_files().is_empty());
    assert!(!clipboard.needs_poll());

    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 5,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("local file response"),
        ClipboardMessage::SendFileContentsResponse(response) if !response.is_error() && response.data() == b"local"
    ));
}

#[test]
fn remote_file_list_clears_pending_expectation_when_capability_is_missing() {
    // oracle: mutant leaking a pending RemoteFileList expectation past a rejected capability check.
    let root = TestDir::new("remote-file-list-cap-leak");
    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&root.0);
    clipboard.set_pasteboard_change_count(40);
    clipboard.set_ready();

    send_remote_file_list_copy(&mut clipboard);
    let _ = messages.try_recv().expect("paste request");

    // Rejected because STREAM_FILECLIP_ENABLED is not negotiated yet.
    clipboard.handle_remote_file_list(vec![FileDescriptor::new("first.txt").with_file_size(4)], None);
    assert!(clipboard.pasteboard_written_files().is_empty());

    // Even if capabilities are enabled later, the previously rejected request must not still be armed.
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.handle_remote_file_list(vec![FileDescriptor::new("second.txt").with_file_size(4)], None);
    assert!(clipboard.pasteboard_written_files().is_empty());
    assert!(!clipboard.needs_poll());
}

#[test]
fn offer_files_excludes_staging_root_and_deduplicates_paths() {
    // oracle: mutant re-advertising staged remote placeholders or duplicate local file URLs.
    let root = TestDir::new("offer-files-filter");
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let staged_file = staging.join("placeholder.txt");
    fs::write(&staged_file, b"remote").expect("create staged placeholder");
    let local_file = root.0.join("real.txt");
    fs::write(&local_file, b"local").expect("create local file");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_files(vec![staged_file, local_file.clone(), local_file]);

    assert!(clipboard.offer_files());
    assert!(matches!(
        messages.try_recv().expect("file offer"),
        ClipboardMessage::SendInitiateFileCopy(files) if files.len() == 1 && files[0].name == "real.txt"
    ));
}

#[test]
fn offer_files_clears_previous_local_offer_when_pasteboard_has_no_files() {
    let root = TestDir::new("offer-files-clears-previous");
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let local_file = root.0.join("first.txt");
    fs::write(&local_file, b"payload").expect("create local file");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_files(vec![local_file]);
    assert!(clipboard.offer_files());
    let _ = messages.try_recv().expect("initial file offer");
    clipboard.lock_local_files(LockDataId(3));

    // oracle: mutant leaving previous unlocked local files servable when offer_files finds no files.
    clipboard.set_pasteboard_files(Vec::new());
    assert!(!clipboard.offer_files());
    clipboard.request_local_file(FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("unlocked response"),
        ClipboardMessage::SendFileContentsResponse(response) if response.is_error()
    ));

    // oracle: spec MS-RDPECLIP §3.1.5.3.2
    clipboard.request_local_file(FileContentsRequest {
        stream_id: 2,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 7,
        data_id: Some(3),
    });
    assert!(matches!(
        messages.try_recv().expect("locked response"),
        ClipboardMessage::SendFileContentsResponse(response) if !response.is_error() && response.data() == b"payload"
    ));
}

#[test]
fn lazy_reads_route_independently_across_concurrent_sessions() {
    // oracle: mutant using a single process-wide lazy event slot so a second MacClipboard overwrites or drops the first.
    let root = TestDir::new("multi-session-lazy");
    let first_path = root.0.join("a.bin");
    let second_path = root.0.join("b.bin");
    let third_path = root.0.join("c.bin");
    fs::write(&first_path, [0; 3]).expect("create first placeholder");
    fs::write(&second_path, [0; 3]).expect("create second placeholder");
    fs::write(&third_path, [0; 3]).expect("create third placeholder");

    let (mut first, first_messages) = clipboard();
    let (mut second, second_messages) = clipboard();
    let first_id = first.session_id();
    let second_id = second.session_id();
    assert_ne!(first_id, second_id);

    first.replace_offer(&first_path, 3);
    second.replace_offer(&second_path, 3);

    let first_reader = {
        let path = first_path.clone();
        std::thread::spawn(move || ClipboardHarness::dispatch_lazy_read(first_id, path))
    };
    let second_reader = {
        let path = second_path.clone();
        std::thread::spawn(move || ClipboardHarness::dispatch_lazy_read(second_id, path))
    };

    let first_request = poll_file_request(&mut first, &first_messages);
    assert!(matches!(second_messages.try_recv(), Err(mpsc::TryRecvError::Empty)));
    first.receive_contents(first_request.stream_id, b"aaa");
    assert!(first_reader.join().expect("join first reader").is_ok());
    assert_eq!(fs::read(&first_path).expect("read first placeholder"), b"aaa");

    let second_request = poll_file_request(&mut second, &second_messages);
    second.receive_contents(second_request.stream_id, b"bbb");
    assert!(second_reader.join().expect("join second reader").is_ok());
    assert_eq!(fs::read(&second_path).expect("read second placeholder"), b"bbb");

    // Dropping the first bridge removes only its own session registration, leaving the second intact.
    drop(first);
    assert!(ClipboardHarness::dispatch_lazy_read(first_id, first_path).is_err());

    second.replace_offer(&third_path, 3);
    let third_reader = {
        let path = third_path.clone();
        std::thread::spawn(move || ClipboardHarness::dispatch_lazy_read(second_id, path))
    };
    let third_request = poll_file_request(&mut second, &second_messages);
    second.receive_contents(third_request.stream_id, b"ccc");
    assert!(third_reader.join().expect("join third reader").is_ok());
    assert_eq!(fs::read(&third_path).expect("read third placeholder"), b"ccc");
}

#[test]
fn sync_policy_gates_local_and_remote_directions_and_keeps_owned_lazy_offer_readable() {
    // oracle: mutant allowing disabled macOS clipboard sessions to overwrite the pasteboard or serve local data.
    let root = TestDir::new("sync-policy");
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let local_file = root.0.join("local.txt");
    fs::write(&local_file, b"local").expect("create local file");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(5);
    assert_eq!(clipboard.sync_policy(), ClipboardSyncPolicy::Bidirectional);
    assert!(!clipboard.owns_os_clipboard());

    clipboard.set_sync_policy(ClipboardSyncPolicy::Disabled);
    assert_eq!(clipboard.sync_policy(), ClipboardSyncPolicy::Disabled);

    // Initialization completes with an empty format list without reading the pasteboard.
    clipboard.handle_request_format_list();
    assert!(matches!(
        messages.try_recv().expect("empty init format list"),
        ClipboardMessage::SendInitiateCopy(formats) if formats.is_empty()
    ));

    clipboard.set_ready();
    clipboard.set_pasteboard_files(vec![local_file]);
    clipboard.set_pasteboard_change_count(6);
    clipboard.poll_pasteboard();
    clipboard.sync_local_clipboard();
    assert!(!clipboard.offer_files());
    assert!(matches!(messages.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Remote reads are rejected promptly when local-to-remote is disabled.
    clipboard.handle_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_UNICODETEXT,
    });
    assert!(matches!(
        messages.try_recv().expect("format data error"),
        ClipboardMessage::SendFormatData(response) if response.is_error()
    ));
    clipboard.request_local_file(FileContentsRequest {
        stream_id: 9,
        index: 0,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 5,
        data_id: None,
    });
    assert!(matches!(
        messages.try_recv().expect("file contents error"),
        ClipboardMessage::SendFileContentsResponse(response) if response.is_error() && response.stream_id() == 9
    ));

    // Remote offers do not clear or overwrite the pasteboard when remote-to-local is disabled.
    send_remote_file_list_copy(&mut clipboard);
    assert_eq!(clipboard.pasteboard_clear_count(), 0);
    assert_eq!(
        clipboard.publish_files(vec![FileDescriptor::new("blocked.txt").with_file_size(4)], Some(1), 6),
        None
    );
    assert!(matches!(messages.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // A late FormatDataResponse arriving after disabling RemoteToLocal must drain pending state without writing to the pasteboard.
    clipboard.set_sync_policy(ClipboardSyncPolicy::Bidirectional);
    clipboard.handle_remote_copy(vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
    assert!(matches!(
        messages.try_recv().expect("remote text request"),
        ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT)
    ));
    assert!(clipboard.needs_poll());
    clipboard.set_sync_policy(ClipboardSyncPolicy::Disabled);
    clipboard.handle_format_data_response(vec![b'x', 0, 0, 0], false);
    assert!(!clipboard.needs_poll());
    assert!(!clipboard.owns_os_clipboard());

    // Publish remote files while Bidirectional, then disable and verify ownership and already-published reads stay alive.
    clipboard.set_sync_policy(ClipboardSyncPolicy::Bidirectional);
    let published = clipboard.publish_files(vec![FileDescriptor::new("keep.txt").with_file_size(4)], Some(7), 7);
    assert_eq!(published, Some(8));
    assert!(clipboard.owns_os_clipboard());

    let placeholder_path = clipboard.pasteboard_written_files()[0][0].clone();
    clipboard.set_sync_policy(ClipboardSyncPolicy::Disabled);
    assert!(clipboard.owns_os_clipboard());

    let read_result = clipboard.request_read(&placeholder_path);
    let ClipboardMessage::SendFileContentsRequest(request) = messages.try_recv().expect("lazy read request") else {
        panic!("expected lazy read request for already-published offer");
    };
    clipboard.receive_contents(request.stream_id, b"done");
    assert!(read_result.try_recv().expect("lazy read result").is_ok());

    // Once another app replaces the pasteboard, sync_local_clipboard pushes local files after re-enabling
    // without falsely restoring pasteboard ownership.
    clipboard.set_pasteboard_change_count(9);
    assert!(!clipboard.owns_os_clipboard());
    clipboard.set_sync_policy(ClipboardSyncPolicy::Bidirectional);
    clipboard.sync_local_clipboard();
    assert!(!clipboard.owns_os_clipboard());
    assert!(matches!(
        messages.try_recv().expect("explicit local sync"),
        ClipboardMessage::SendInitiateFileCopy(files) if files.len() == 1 && files[0].name == "local.txt"
    ));
}

#[test]
fn disabling_local_to_remote_revokes_cached_cliprdr_file_list() {
    // oracle: mutant leaving Cliprdr's cached local_file_list readable via FileGroupDescriptorW after disabling local-to-remote.
    let root = TestDir::new("revoke-file-list");
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).expect("create staging directory");
    let local_file = root.0.join("secret.txt");
    fs::write(&local_file, b"secret").expect("create local file");

    let (mut clipboard, messages) = clipboard();
    clipboard.set_download_root(&staging);
    clipboard.set_capabilities(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    clipboard.set_pasteboard_change_count(1);
    clipboard.set_ready();
    clipboard.set_pasteboard_files(vec![local_file]);

    assert!(clipboard.offer_files());
    let ClipboardMessage::SendInitiateFileCopy(files) = messages.try_recv().expect("initial file offer") else {
        panic!("expected local file offer");
    };

    let mut cliprdr = CliprdrClient::new(StubClipboard::new().backend_factory().build_cliprdr_backend());
    *cliprdr.__test_state_mut() = CliprdrState::Ready;
    *cliprdr.__test_capabilities_mut() = Capabilities::new(
        ClipboardProtocolVersion::V2,
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED,
    );
    let _ = cliprdr.initiate_file_copy(files).expect("cache file list in Cliprdr");
    assert!(cliprdr.__test_local_file_list().is_some());

    // Disabling local-to-remote revokes the advertised local file list through the channel.
    clipboard.set_sync_policy(ClipboardSyncPolicy::Disabled);
    let ClipboardMessage::SendInitiateCopy(formats) = messages.try_recv().expect("file offer revocation") else {
        panic!("expected empty format list revoking local file offer");
    };
    assert!(formats.is_empty());
    let _ = cliprdr.initiate_copy(&formats).expect("apply empty format list");
    assert!(cliprdr.__test_local_file_list().is_none());

    // A subsequent peer request for FileGroupDescriptorW (0xC0FE) must not be answered from cache.
    let request = ClipboardPdu::FormatDataRequest(FormatDataRequest {
        format: ClipboardFormatId::new(0xC0FE),
    });
    let payload = ironrdp_core::encode_vec(&request).expect("encode format data request");
    let responses = cliprdr.process(&payload).expect("process format data request");
    assert!(responses.is_empty());
}
