//! WSLg's shared memory window presentation, from a named section in the session namespace to the viewer's window
//! pixels.

use core::ptr::NonNull;

use ironrdp_client::output_channel::{OutputEventReceiver, OutputEventSender, output_channel};
use ironrdp_client::rdp::RdpOutputEvent;
use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_gfxredir::pdu::{
    CapabilitySet, CreateBufferPdu, OpenPoolPdu, PIXEL_FORMAT_ARGB_8888, PresentBufferPdu, Rect32,
};
use ironrdp_gfxredir::{GfxRedirClient, GfxRedirPdu};
use ironrdp_viewer::rail::WindowPixels;
use tokio::sync::watch;
use uuid::Uuid;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::HSTRING;

const CHANNEL_ID: u32 = 7;
/// The session's own object directory, standing in for WSLg's `WSL\{VMId}\wslg`.
const DIRECTORY: &str = "Local";
const PAGE_SIZE: u32 = 4096;
const WINDOW_ID: u64 = 0x2A;

// oracle: spec wayland.xml §wl_shm argb8888 ("[31:0] A:R:G:B 8:8:8:8 little endian")
// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/compositor.c (weston_surface_copy_content: "Pixman formats are premultiplied")
#[tokio::test]
async fn window_pixels_in_shared_memory_reach_the_viewer_window_with_their_alpha() {
    let section = Section::create(PAGE_SIZE);
    section.write(
        0,
        &[
            0x10, 0x20, 0x30, 0x80, // pixel (0, 0): B, G, R, A, premultiplied
            0x40, 0x50, 0x60, 0xFF, // pixel (1, 0)
        ],
    );
    let (sender, mut receiver) = output_channel(4);
    let mut client = ready_client(&sender, &section.name, PAGE_SIZE);

    let replies = process(&mut client, &present_pdu(9));

    assert_eq!(
        replies,
        [GfxRedirPdu::PresentBufferAck {
            window_id: WINDOW_ID,
            present_id: 9,
        }]
    );
    let mut window = WindowPixels::default();
    for update in surface_updates(&sender, &mut receiver).await {
        assert_eq!(update.window_id, WINDOW_ID);
        window.apply((update.width, update.height), &update.region, &update.data);
    }
    assert_eq!((window.width, window.height), (2, 1));
    // 0x30 * 255 / 0x80 rounds to 0x60, 0x20 to 0x40 and 0x10 to 0x20.
    assert_eq!(window.pixels, [0x8060_4020, 0xFF60_5040]);
}

// oracle: mutant the section name joined to the directory unchecked, so `Local\…` names a section outside it
#[tokio::test]
async fn a_section_name_that_leaves_the_directory_is_not_mapped() {
    let section = Section::create(PAGE_SIZE);
    section.write(0, &[0xFF; 8]);
    // `Local` inside the session's directory links back to it, so the joined name would reach the section.
    let escaping = format!(r"Local\{}", section.name);
    assert!(Section::exists(&format!(r"{DIRECTORY}\{escaping}")));
    let (sender, mut receiver) = output_channel(4);
    let mut client = ready_client(&sender, &escaping, PAGE_SIZE);

    let replies = process(&mut client, &present_pdu(1));

    assert_eq!(replies.len(), 1, "the present is still acknowledged");
    assert!(surface_updates(&sender, &mut receiver).await.is_empty());
}

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp (shared memory files are whole pages, so a pool
// larger than its section is a server error the client must survive)
#[tokio::test]
async fn a_pool_larger_than_its_section_is_not_mapped() {
    let section = Section::create(PAGE_SIZE);
    let (sender, mut receiver) = output_channel(4);
    let mut client = ready_client(&sender, &section.name, 2 * PAGE_SIZE);

    let replies = process(&mut client, &present_pdu(1));

    assert_eq!(replies.len(), 1, "the present is still acknowledged");
    assert!(surface_updates(&sender, &mut receiver).await.is_empty());
}

/// A graphics redirection client with the presenter a WSLg RemoteApp session uses, a pool on `section_name` of
/// `pool_size` bytes, and a 2x1 ARGB buffer at its start.
fn ready_client(sender: &OutputEventSender, section_name: &str, pool_size: u32) -> GfxRedirClient {
    let mut client = GfxRedirClient::new(ironrdp_client::__test_wslg_presenter(DIRECTORY, sender.clone()));
    client.start(CHANNEL_ID).expect("start");
    process(&mut client, &GfxRedirPdu::CapsConfirm(CapabilitySet::version_2_0()));
    process(
        &mut client,
        &GfxRedirPdu::OpenPool(OpenPoolPdu {
            pool_id: 1,
            pool_size: u64::from(pool_size),
            section_name: section_name.to_owned(),
        }),
    );
    process(
        &mut client,
        &GfxRedirPdu::CreateBuffer(CreateBufferPdu {
            pool_id: 1,
            buffer_id: 3,
            offset: 0,
            stride: 8,
            width: 2,
            height: 1,
            format: PIXEL_FORMAT_ARGB_8888,
        }),
    );
    client
}

fn present_pdu(present_id: u64) -> GfxRedirPdu {
    GfxRedirPdu::PresentBuffer(PresentBufferPdu {
        timestamp: 0,
        present_id,
        window_id: WINDOW_ID,
        buffer_id: 3,
        orientation: 0,
        target_width: 0,
        target_height: 0,
        dirty_rect: Rect32 {
            left: 0,
            top: 0,
            width: 2,
            height: 1,
        },
        opaque_rects: Vec::new(),
    })
}

fn process(client: &mut GfxRedirClient, pdu: &GfxRedirPdu) -> Vec<GfxRedirPdu> {
    client
        .process(CHANNEL_ID, &encode_vec(pdu).expect("encode"))
        .expect("process")
        .iter()
        .map(|message| decode(&encode_vec(message.as_ref()).expect("encode reply")).expect("decode reply"))
        .collect()
}

/// Window surface updates the presenter deferred.
async fn surface_updates(
    sender: &OutputEventSender,
    receiver: &mut OutputEventReceiver,
) -> Vec<ironrdp_egfx::compositor::WindowUpdate> {
    let (_close_sender, mut close_receiver) = watch::channel(false);
    assert!(
        sender
            .__test_send_deferred(&mut close_receiver)
            .await
            .expect("output channel is open")
    );
    let mut updates = Vec::new();
    while let Ok(event) = tokio::time::timeout(core::time::Duration::from_millis(50), receiver.recv()).await {
        match event {
            Some(RdpOutputEvent::WindowSurfaceUpdates(batch)) => updates.extend(batch),
            Some(_) => {}
            None => break,
        }
    }
    updates
}

/// A page-file-backed section in the session's object directory, as WSL exposes a shared memory file.
struct Section {
    /// Name inside [`DIRECTORY`].
    name: String,
    handle: HANDLE,
    view: NonNull<u8>,
    len: usize,
}

impl Section {
    fn create(size: u32) -> Self {
        let name = format!("ironrdp-gfxredir-{}", Uuid::new_v4());
        let full_name = HSTRING::from(format!(r"{DIRECTORY}\{name}"));
        // SAFETY: the name is a null-terminated wide string that outlives the call.
        let handle = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, size, &full_name) }
            .expect("create a named section");
        let len = usize::try_from(size).expect("size fits usize");
        // SAFETY: `handle` is the section created above, which is `len` bytes long.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, len) };
        let view = NonNull::new(view.Value.cast::<u8>()).expect("map the section");
        Self {
            name,
            handle,
            view,
            len,
        }
    }

    fn exists(full_name: &str) -> bool {
        // SAFETY: the name is a null-terminated wide string that outlives the call.
        match unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &HSTRING::from(full_name)) } {
            Ok(handle) => {
                // SAFETY: `handle` was opened above and is not used again.
                let _ = unsafe { CloseHandle(handle) };
                true
            }
            Err(_) => false,
        }
    }

    fn write(&self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= self.len);
        // SAFETY: `offset` is within the view, checked above.
        let target = unsafe { self.view.as_ptr().add(offset) };
        // SAFETY: `target..target + bytes.len()` lies within the writable view, checked above, and `bytes` is a
        // distinct buffer.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len()) };
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: self.view.as_ptr().cast(),
        };
        // SAFETY: this wrapper owns the view and unmaps it once.
        let _ = unsafe { UnmapViewOfFile(view) };
        // SAFETY: this wrapper owns the handle and closes it once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}
