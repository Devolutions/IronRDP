use core::time::Duration;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileDescriptor, LockDataId,
};
use ironrdp_cliprdr_native::macos_test_support::ClipboardHarness;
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
