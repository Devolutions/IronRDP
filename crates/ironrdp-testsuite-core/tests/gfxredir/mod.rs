use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::{DvcMessage, DvcProcessor as _};
use ironrdp_gfxredir::pdu::{
    CapabilitySet, CreateBufferPdu, OpenPoolPdu, PIXEL_FORMAT_ARGB_8888, PIXEL_FORMAT_XRGB_8888, PresentBufferPdu,
    Rect32,
};
use ironrdp_gfxredir::{GfxRedirBackend, GfxRedirClient, GfxRedirPdu, SharedMemoryPool, WindowPresentation};

const CHANNEL_ID: u32 = 3;
const SECTION: &str = "{6f1c2a10-0000-4000-8000-1a2b3c4d5e6f}";
const WINDOW_ID: u64 = 0x20;

// oracle: reference microsoft/FreeRDP-mirror@f31f15e7cc3d:channels/gfxredir/server/gfxredir_main.c
#[test]
fn open_pool_from_the_wslg_compositor_decodes() {
    let mut bytes = vec![
        0x0A, 0x00, 0x00, 0x00, // cmdId: GFXREDIR_CMDID_OPEN_POOL
        0x6A, 0x00, 0x00, 0x00, // length: 8 + 20 + 39 * 2 = 106
        0x01, 0, 0, 0, 0, 0, 0, 0, // poolId
        0x00, 0x10, 0, 0, 0, 0, 0, 0, // poolSize: 4096
        0x27, 0x00, 0x00, 0x00, // sectionNameLength: 39 characters, terminator included
    ];
    bytes.extend(SECTION.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));

    let pdu: GfxRedirPdu = decode(bytes.as_slice()).expect("decode Open Pool");

    assert_eq!(
        pdu,
        GfxRedirPdu::OpenPool(OpenPoolPdu {
            pool_id: 1,
            pool_size: 4096,
            section_name: SECTION.to_owned(),
        })
    );
}

// oracle: reference microsoft/FreeRDP-mirror@f31f15e7cc3d:channels/gfxredir/server/gfxredir_main.c
#[test]
fn present_buffer_without_opaque_rectangles_carries_one_zero_rectangle() {
    let mut bytes = vec![
        0x0E, 0x00, 0x00, 0x00, // cmdId: GFXREDIR_CMDID_PRESENT_BUFFER
        0x58, 0x00, 0x00, 0x00, // length: 8 + 64 + 16 = 88
    ];
    for field in [7u64, 9, WINDOW_ID, 5] {
        bytes.extend(field.to_le_bytes()); // timestamp, presentId, windowId, bufferId
    }
    for field in [0u32, 4, 2, 1, 0, 2, 2, 0] {
        // orientation, targetWidth, targetHeight, dirtyRect (left, top, width, height), numOpaqueRects
        bytes.extend(field.to_le_bytes());
    }
    bytes.extend([0u8; 16]); // the zero rectangle written when numOpaqueRects is 0

    let pdu: GfxRedirPdu = decode(bytes.as_slice()).expect("decode Present Buffer");

    assert_eq!(
        pdu,
        GfxRedirPdu::PresentBuffer(PresentBufferPdu {
            timestamp: 7,
            present_id: 9,
            window_id: WINDOW_ID,
            buffer_id: 5,
            orientation: 0,
            target_width: 4,
            target_height: 2,
            dirty_rect: Rect32 {
                left: 1,
                top: 0,
                width: 2,
                height: 2,
            },
            opaque_rects: Vec::new(),
        })
    );
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c
#[test]
fn client_advertises_version_2_0_when_the_channel_opens() {
    // The WSLg compositor selects a capability set of version 2.0 or later and, without one, never
    // completes activation.
    let mut client = GfxRedirClient::new(Box::new(FakeBackend::default()));

    let messages = client.start(CHANNEL_ID).expect("start");

    assert_eq!(
        encode_messages(&messages),
        [vec![
            0x08, 0x00, 0x00, 0x00, // cmdId: GFXREDIR_CMDID_CAPS_ADVERTISE
            0x18, 0x00, 0x00, 0x00, // length: 8 + 16
            0x43, 0x41, 0x50, 0x53, // signature: "CAPS"
            0x00, 0x20, 0x00, 0x00, // version: GFXREDIR_CAPS_VERSION2_0
            0x10, 0x00, 0x00, 0x00, // length: 12 + 4
            0x00, 0x00, 0x00, 0x00, // supportedFeatures
        ]]
    );
}

// oracle: spec wayland.xml §wl_shm argb8888 ("[31:0] A:R:G:B 8:8:8:8 little endian")
// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/compositor.c (weston_surface_copy_content: "Pixman formats are premultiplied")
#[test]
fn presented_argb_pixels_reach_the_window_as_straight_rgba() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 2, 1, 2, PIXEL_FORMAT_ARGB_8888);
    backend.write(
        0,
        &[
            0x10, 0x20, 0x30, 0x80, // pixel (0, 0): B, G, R, A, premultiplied
            0x40, 0x50, 0x60, 0xFF, // pixel (1, 0)
        ],
    );

    present(&mut client, 1, 0, 0, 2, 1);

    assert_eq!(
        backend.presentations(),
        [WindowPresentation {
            window_id: WINDOW_ID,
            width: 2,
            height: 1,
            left: 0,
            top: 0,
            right: 2,
            bottom: 1,
            rgba: vec![0x60, 0x40, 0x20, 0x80, 0x60, 0x50, 0x40, 0xFF],
        }]
    );
}

#[test]
fn fully_transparent_pixels_are_presented_black() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 1, 1, 1, PIXEL_FORMAT_ARGB_8888);
    backend.write(0, &[0x10, 0x20, 0x30, 0x00]);

    present(&mut client, 1, 0, 0, 1, 1);

    assert_eq!(backend.presentations()[0].rgba, [0, 0, 0, 0]);
}

// oracle: reference microsoft/FreeRDP-mirror@f31f15e7cc3d:include/freerdp/channels/gfxredir.h
#[test]
fn xrgb_pixels_are_presented_opaque() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 1, 1, 1, PIXEL_FORMAT_XRGB_8888);
    backend.write(0, &[0x10, 0x20, 0x30, 0x00]);

    present(&mut client, 1, 0, 0, 1, 1);

    assert_eq!(backend.presentations()[0].rgba, [0x30, 0x20, 0x10, 0xFF]);
}

#[test]
fn only_the_dirty_rectangle_is_presented() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 3, 2, 3, PIXEL_FORMAT_ARGB_8888);
    backend.write(0, &[0xAA; 3 * 2 * 4]);

    present(&mut client, 1, 1, 1, 2, 1);

    let presentation = &backend.presentations()[0];
    assert_eq!(
        (
            presentation.left,
            presentation.top,
            presentation.right,
            presentation.bottom
        ),
        (1, 1, 3, 2)
    );
    assert_eq!(presentation.rgba.len(), 2 * 4);
}

// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdprail.c
#[test]
fn every_present_is_acknowledged_even_when_nothing_can_be_shown() {
    // The WSLg compositor waits for the acknowledgement before it draws into the buffer again.
    let mut client = GfxRedirClient::new(Box::new(FakeBackend::default()));
    client.start(CHANNEL_ID).unwrap();

    let replies = process(&mut client, &present_pdu(77, 0, 0, 1, 1));

    assert_eq!(
        replies,
        [GfxRedirPdu::PresentBufferAck {
            window_id: WINDOW_ID,
            present_id: 77,
        }]
    );
}

#[test]
fn a_window_whose_presentation_was_dropped_is_presented_whole_next_time() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 2, 2, 2, PIXEL_FORMAT_ARGB_8888);
    backend.write(0, &[0x11; 2 * 2 * 4]);
    backend.reject_next();

    present(&mut client, 1, 0, 0, 1, 1);
    present(&mut client, 2, 1, 1, 1, 1);

    let presentations = backend.presentations();
    let last = presentations.last().expect("the second presentation was accepted");
    assert_eq!((last.left, last.top, last.right, last.bottom), (0, 0, 2, 2));
}

#[test]
fn an_empty_buffer_is_never_presented() {
    let backend = FakeBackend::default();
    let mut client = GfxRedirClient::new(Box::new(backend.clone()));
    client.start(CHANNEL_ID).unwrap();
    open_pool(&mut client, 16);
    process(
        &mut client,
        &GfxRedirPdu::CreateBuffer(CreateBufferPdu {
            pool_id: 1,
            buffer_id: 5,
            offset: 0,
            stride: 0,
            width: 0,
            height: 1,
            format: PIXEL_FORMAT_ARGB_8888,
        }),
    );

    let replies = process(&mut client, &with_target(present_pdu(1, 0, 0, 1, 1), 1, 1));

    assert!(backend.presentations().is_empty());
    assert_eq!(replies.len(), 1, "the present is still acknowledged");
}

#[test]
fn a_target_far_larger_than_the_pool_is_not_presented() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 1, 1, 1, PIXEL_FORMAT_ARGB_8888);

    let replies = process(&mut client, &with_target(present_pdu(1, 0, 0, 1, 1), 65536, 65536));

    assert!(backend.presentations().is_empty());
    assert_eq!(replies.len(), 1, "the present is still acknowledged");
}

#[test]
fn a_rotated_present_is_acknowledged_but_not_shown() {
    let backend = FakeBackend::default();
    let mut client = ready_client(&backend, 1, 1, 1, PIXEL_FORMAT_ARGB_8888);
    let GfxRedirPdu::PresentBuffer(mut rotated) = present_pdu(1, 0, 0, 1, 1) else {
        unreachable!()
    };
    rotated.orientation = 90;

    let replies = process(&mut client, &GfxRedirPdu::PresentBuffer(rotated));

    assert!(backend.presentations().is_empty());
    assert_eq!(replies.len(), 1, "the present is still acknowledged");
}

#[test]
fn a_buffer_outside_its_pool_is_never_read() {
    let backend = FakeBackend::default();
    let mut client = GfxRedirClient::new(Box::new(backend.clone()));
    client.start(CHANNEL_ID).unwrap();
    open_pool(&mut client, 16);
    process(
        &mut client,
        &GfxRedirPdu::CreateBuffer(CreateBufferPdu {
            pool_id: 1,
            buffer_id: 5,
            offset: 8,
            stride: 8,
            width: 2,
            height: 2,
            format: PIXEL_FORMAT_ARGB_8888,
        }),
    );

    present(&mut client, 1, 0, 0, 2, 2);

    assert!(backend.presentations().is_empty());
}

fn ready_client(backend: &FakeBackend, width: u32, height: u32, stride_pixels: u32, format: u32) -> GfxRedirClient {
    let mut client = GfxRedirClient::new(Box::new(backend.clone()));
    client.start(CHANNEL_ID).unwrap();
    process(&mut client, &GfxRedirPdu::CapsConfirm(CapabilitySet::version_2_0()));
    open_pool(&mut client, usize::try_from(stride_pixels * height * 4).unwrap());
    process(
        &mut client,
        &GfxRedirPdu::CreateBuffer(CreateBufferPdu {
            pool_id: 1,
            buffer_id: 5,
            offset: 0,
            stride: stride_pixels * 4,
            width,
            height,
            format,
        }),
    );
    client
}

fn open_pool(client: &mut GfxRedirClient, size: usize) {
    process(
        client,
        &GfxRedirPdu::OpenPool(OpenPoolPdu {
            pool_id: 1,
            pool_size: u64::try_from(size).unwrap(),
            section_name: SECTION.to_owned(),
        }),
    );
}

fn present_pdu(present_id: u64, left: u32, top: u32, width: u32, height: u32) -> GfxRedirPdu {
    GfxRedirPdu::PresentBuffer(PresentBufferPdu {
        timestamp: 0,
        present_id,
        window_id: WINDOW_ID,
        buffer_id: 5,
        orientation: 0,
        target_width: 0,
        target_height: 0,
        dirty_rect: Rect32 {
            left,
            top,
            width,
            height,
        },
        opaque_rects: Vec::new(),
    })
}

fn with_target(pdu: GfxRedirPdu, target_width: u32, target_height: u32) -> GfxRedirPdu {
    let GfxRedirPdu::PresentBuffer(mut present) = pdu else {
        unreachable!()
    };
    present.target_width = target_width;
    present.target_height = target_height;
    GfxRedirPdu::PresentBuffer(present)
}

fn present(client: &mut GfxRedirClient, present_id: u64, left: u32, top: u32, width: u32, height: u32) {
    process(client, &present_pdu(present_id, left, top, width, height));
}

fn process(client: &mut GfxRedirClient, pdu: &GfxRedirPdu) -> Vec<GfxRedirPdu> {
    let messages = client.process(CHANNEL_ID, &encode_vec(pdu).unwrap()).expect("process");
    encode_messages(&messages)
        .iter()
        .map(|bytes| decode(bytes.as_slice()).expect("decode reply"))
        .collect()
}

fn encode_messages(messages: &[DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).unwrap())
        .collect()
}

#[derive(Default)]
struct FakeState {
    memory: Vec<u8>,
    presentations: Vec<WindowPresentation>,
    reject_next: bool,
}

#[derive(Clone, Default)]
struct FakeBackend {
    state: Arc<Mutex<FakeState>>,
}

impl FakeBackend {
    fn write(&self, offset: usize, bytes: &[u8]) {
        self.state.lock().unwrap().memory[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn reject_next(&self) {
        self.state.lock().unwrap().reject_next = true;
    }

    fn presentations(&self) -> Vec<WindowPresentation> {
        self.state.lock().unwrap().presentations.clone()
    }
}

struct FakePool {
    state: Arc<Mutex<FakeState>>,
}

impl SharedMemoryPool for FakePool {
    fn len(&self) -> usize {
        self.state.lock().unwrap().memory.len()
    }

    fn read(&self, offset: usize, dst: &mut [u8]) -> bool {
        let state = self.state.lock().unwrap();
        match state.memory.get(offset..offset + dst.len()) {
            Some(source) => {
                dst.copy_from_slice(source);
                true
            }
            None => false,
        }
    }
}

impl GfxRedirBackend for FakeBackend {
    fn open_pool(&mut self, section_name: &str, size: u64) -> Option<Box<dyn SharedMemoryPool>> {
        assert_eq!(section_name, SECTION);
        self.state.lock().unwrap().memory = vec![0; usize::try_from(size).unwrap()];
        Some(Box::new(FakePool {
            state: Arc::clone(&self.state),
        }))
    }

    fn present(&mut self, presentation: WindowPresentation) -> bool {
        let mut state = self.state.lock().unwrap();
        if core::mem::take(&mut state.reject_next) {
            return false;
        }
        state.presentations.push(presentation);
        true
    }
}
