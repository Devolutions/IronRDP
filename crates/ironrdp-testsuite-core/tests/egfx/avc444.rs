//! AVC444 and AVC444v2 decoding, from the server's sub-streams to the client's output.
//!
//! The views travel through a decoder that returns the planes it was given, so the tests check the
//! view packing, the stream handling and the color conversion without H.264 quantization.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ironrdp_core::{MonotonicInstant, encode_vec};
use ironrdp_dvc::{DvcMessage, DvcProcessor as _};
use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::decode::{
    DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder, Yuv420Frame,
};
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet, Encoding, GfxPdu, ResetGraphicsPdu};
use ironrdp_egfx::server::GraphicsPipelineServer;
use ironrdp_graphics::zgfx::wrap_uncompressed;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use proptest::prelude::*;
use rstest::rstest;

/// Neither dimension is a whole number of macroblocks, so the views carry padding.
const WIDTH: u16 = 40;
const HEIGHT: u16 = 24;

/// Largest per-channel difference the integer color transforms of MS-RDPEGFX 3.3.8.3.1 leave
/// after a round trip.
const TOLERANCE: u8 = 4;

// ============================================================================
// Plane-transport decoder
// ============================================================================

/// A decoder whose bitstream is the view itself, as written by [`pack`].
struct PlaneDecoder;

/// Splits a view written by [`pack`] into its size and planes.
fn unpack(data: &[u8]) -> DecoderResult<(u16, u16, [&[u8]; 3])> {
    let header = data.get(..4).ok_or_else(|| DecoderError::msg("missing view header"))?;
    let width = u16::from_le_bytes([header[0], header[1]]);
    let height = u16::from_le_bytes([header[2], header[3]]);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let luma_size = usize::from(width) * usize::from(height);
    let chroma_size = usize::from(chroma_width) * usize::from(chroma_height);
    let planes = &data[4..];
    if planes.len() != luma_size + 2 * chroma_size {
        return Err(DecoderError::msg("view size mismatch"));
    }
    let (y, chroma) = planes.split_at(luma_size);
    let (u, v) = chroma.split_at(chroma_size);
    Ok((width, height, [y, u, v]))
}

impl H264Decoder for PlaneDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.decode_yuv420(data).map(|view| view.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let (width, height, [y, u, v]) = unpack(data)?;
        Yuv420Frame::new(
            width,
            height,
            y.to_vec(),
            usize::from(width),
            u.to_vec(),
            v.to_vec(),
            usize::from(width.div_ceil(2)),
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

/// What an [`AsyncPlaneDecoder`] holds: the views submitted and not returned yet, and those
/// returned and not polled yet, oldest first.
#[derive(Default)]
struct AsyncPlaneState {
    decoding: VecDeque<DecoderResult<Yuv420Frame>>,
    returned: VecDeque<DecoderResult<DecodedPicture>>,
}

/// A handle on an [`AsyncPlaneDecoder`]'s pictures, which stay pending until the test returns them.
#[derive(Clone, Default)]
struct AsyncPlanes(Arc<Mutex<AsyncPlaneState>>);

impl AsyncPlanes {
    fn pending(&self) -> usize {
        self.0.lock().unwrap().decoding.len()
    }

    /// Returns the oldest pending view as the planes it carries.
    fn return_next(&self) {
        let mut state = self.0.lock().unwrap();
        let view = state.decoding.pop_front().expect("a pending view");
        state.returned.push_back(view.map(DecodedPicture::from));
    }

    /// Returns the oldest pending view converted to RGBA, as a browser that converts it itself does.
    fn return_next_as_rgba(&self) {
        let mut state = self.0.lock().unwrap();
        let view = state.decoding.pop_front().expect("a pending view");
        state
            .returned
            .push_back(view.map(|view| DecodedPicture::from(view.to_rgba())));
    }

    fn fail_next(&self) {
        let mut state = self.0.lock().unwrap();
        let _view = state.decoding.pop_front().expect("a pending view");
        state.returned.push_back(Err(DecoderError::msg("corrupt picture")));
    }

    fn return_all(&self) {
        while 0 < self.pending() {
            self.return_next();
        }
    }
}

/// A [`PlaneDecoder`] that returns its pictures later, through `poll_decoded`, as a browser's does.
struct AsyncPlaneDecoder(AsyncPlanes);

impl H264Decoder for AsyncPlaneDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("this decoder only decodes asynchronously"))
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        let view = PlaneDecoder.decode_yuv420(data);
        self.0.0.lock().unwrap().decoding.push_back(view);
        Ok(DecodeStatus::Pending)
    }

    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        self.0.0.lock().unwrap().returned.pop_front()
    }

    fn submit_returns_yuv420(&self) -> bool {
        true
    }
}

/// Where the planes of the picture given to [`ReusingDecoder`] were before and after each decode.
type PlaneLog = Arc<Mutex<Vec<(usize, usize)>>>;

/// A [`PlaneDecoder`] that decodes into the picture it is given, and logs that picture's planes.
struct ReusingDecoder(PlaneLog);

impl H264Decoder for ReusingDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        PlaneDecoder.decode(data)
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        PlaneDecoder.decode_yuv420(data)
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        let plane = |out: &Yuv420Frame| out.luma_row(0).map_or(0, |row| row.as_ptr().addr());
        let before = plane(out);
        let (width, height, [y, u, v]) = unpack(data)?;
        out.refill(
            width,
            height,
            y,
            usize::from(width),
            u,
            v,
            usize::from(width.div_ceil(2)),
        )?;
        self.0.lock().unwrap().push((before, plane(out)));
        Ok(())
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

fn pack(view: &Yuv420Frame) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&view.width().to_le_bytes());
    data.extend_from_slice(&view.height().to_le_bytes());
    for row in (0..).map_while(|row| view.luma_row(row)) {
        data.extend_from_slice(row);
    }
    for row in (0..).map_while(|row| view.u_row(row)) {
        data.extend_from_slice(row);
    }
    for row in (0..).map_while(|row| view.v_row(row)) {
        data.extend_from_slice(row);
    }
    data
}

// ============================================================================
// Pictures
// ============================================================================

/// A per-pixel checkerboard of two colors, which 4:2:0 subsampling cannot keep.
///
/// The pair changes every eight pixels, so the picture also has large-scale structure. Each pair
/// differs enough in both U and V that the reverse chroma filter of MS-RDPEGFX 3.3.8.3.2 applies
/// rather than keeping the subsampled value.
fn checkerboard(seed: usize) -> Vec<u8> {
    checkerboard_of(seed, usize::from(WIDTH), usize::from(HEIGHT))
}

fn checkerboard_of(seed: usize, width: usize, height: usize) -> Vec<u8> {
    const PAIRS: [[[u8; 3]; 2]; 4] = [
        [[220, 30, 40], [20, 70, 230]],
        [[30, 200, 40], [200, 40, 220]],
        [[240, 220, 30], [20, 150, 170]],
        [[250, 120, 20], [40, 90, 250]],
    ];
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let pair = PAIRS[(x / 8 + y / 8 + seed) % PAIRS.len()];
            rgba.extend_from_slice(&pair[(x + y) % 2]);
            rgba.push(0xFF);
        }
    }
    rgba
}

fn max_difference(actual: &[u8], expected: &[u8]) -> u8 {
    assert_eq!(actual.len(), expected.len(), "pictures differ in size");
    actual
        .iter()
        .zip(expected)
        .map(|(actual, expected)| actual.abs_diff(*expected))
        .max()
        .unwrap_or(0)
}

fn full_rect() -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: 0,
        top: 0,
        right: WIDTH,
        bottom: HEIGHT,
    }
}

fn region(left: u16, right: u16) -> Avc420Region {
    rect_region(left, 0, right, HEIGHT)
}

fn rect_region(left: u16, top: u16, right: u16, bottom: u16) -> Avc420Region {
    Avc420Region {
        left,
        top,
        right,
        bottom,
        quantization_parameter: 22,
        quality: 100,
    }
}

fn gray(level: u8) -> Vec<u8> {
    [level, level, level, 0xFF].repeat(usize::from(WIDTH) * usize::from(HEIGHT))
}

// ============================================================================
// Server to client
// ============================================================================

/// A server and a client that negotiated capabilities and share one mapped surface.
struct Session {
    server: GraphicsPipelineServer,
    client: GraphicsPipelineClient,
    surface_id: u16,
    /// What the client has painted, tightly packed RGBA.
    canvas: Vec<u8>,
}

impl Session {
    fn new() -> Self {
        Self::with_decoder(Box::new(PlaneDecoder))
    }

    /// A session whose client decodes asynchronously, with the handle that returns its pictures.
    fn asynchronous() -> (Self, AsyncPlanes) {
        let planes = AsyncPlanes::default();
        (Self::with_decoder(Box::new(AsyncPlaneDecoder(planes.clone()))), planes)
    }

    fn with_decoder(decoder: Box<dyn H264Decoder>) -> Self {
        struct ServerSink;
        impl ironrdp_egfx::server::GraphicsPipelineHandler for ServerSink {
            fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}
            fn on_ready(&mut self, _negotiated: &CapabilitySet) {}
        }
        struct ClientSink;
        impl ironrdp_egfx::client::GraphicsPipelineHandler for ClientSink {}

        let mut server = GraphicsPipelineServer::new(Box::new(ServerSink));
        let mut client = GraphicsPipelineClient::new(Box::new(ClientSink), Some(decoder));
        for advertise in client.start(0).expect("client start") {
            for confirm in server
                .process(0, &bytes(&advertise))
                .expect("server takes the advertisement")
            {
                client
                    .process(0, &bytes(&confirm))
                    .expect("client takes the confirmation");
            }
        }
        let mut session = Self {
            server,
            client,
            surface_id: 0,
            canvas: vec![0; usize::from(WIDTH) * usize::from(HEIGHT) * 4],
        };
        session.flush();

        session.server.set_output_dimensions(WIDTH, HEIGHT);
        session.surface_id = session.server.create_surface(WIDTH, HEIGHT).expect("surface");
        assert!(session.server.map_surface_to_output(session.surface_id, 0, 0));
        session.flush();
        session
    }

    /// Delivers the server's queued PDUs to the client and paints the client's output.
    fn flush(&mut self) {
        for message in self.server.drain_output() {
            let responses = self.client.process(0, &bytes(&message)).expect("client takes the PDU");
            self.answer(responses);
        }
        self.paint_output();
    }

    /// Has the client paint the pictures its decoder returned, as the session's poll does.
    fn poll(&mut self) {
        let responses = self
            .client
            .poll_decoded(MonotonicInstant::from_millis(0))
            .expect("the held commands apply");
        self.answer(responses);
        self.paint_output();
    }

    fn answer(&mut self, responses: Vec<DvcMessage>) {
        for response in responses {
            self.server
                .process(0, &bytes(&response))
                .expect("server takes the response");
        }
    }

    fn paint_output(&mut self) {
        let row_bytes = usize::from(WIDTH) * 4;
        for update in self.client.drain_output() {
            let width = usize::from(update.region.right - update.region.left) * 4;
            for (row, pixels) in update.data.chunks_exact(width).enumerate() {
                let start = (usize::from(update.region.top) + row) * row_bytes + usize::from(update.region.left) * 4;
                self.canvas[start..start + width].copy_from_slice(pixels);
            }
        }
    }

    fn send(
        &mut self,
        layout: Avc444Layout,
        encoding: Encoding,
        stream1: (&Yuv420Frame, &[Avc420Region]),
        stream2: Option<(&Yuv420Frame, &[Avc420Region])>,
    ) {
        let data1 = pack(stream1.0);
        let data2 = stream2.map(|(view, _)| pack(view));
        let regions2 = stream2.map(|(_, regions)| regions);
        let sent = match layout {
            Avc444Layout::V1 => {
                assert_ne!(
                    encoding,
                    Encoding::CHROMA,
                    "the server sends AVC444 chroma only with luma"
                );
                self.server
                    .try_send_avc444_frame(self.surface_id, &data1, stream1.1, data2.as_deref(), regions2, 0)
            }
            Avc444Layout::V2 => self.server.try_send_avc444v2_frame(
                self.surface_id,
                encoding,
                &data1,
                stream1.1,
                data2.as_deref(),
                regions2,
                0,
            ),
        };
        sent.expect("the server queues the frame");
        self.flush();
    }
}

fn bytes(message: &DvcMessage) -> Vec<u8> {
    encode_vec(message.as_ref()).expect("encode DVC message")
}

// ============================================================================
// Tests
// ============================================================================

// oracle: spec MS-RDPEGFX §3.3.8.3.2
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn views_recombine_into_the_original_picture(#[case] layout: Avc444Layout) {
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let (main, auxiliary) = picture.split(layout).expect("views");

    let mut combined = Yuv444Frame::new(WIDTH, HEIGHT);
    combined.apply_main_view(&main, &[full_rect()]);
    let subsampled = combined.to_rgba(&full_rect());
    combined.apply_auxiliary_view(layout, &auxiliary, &[full_rect()]);
    let recombined = combined.to_rgba(&full_rect());

    let difference = max_difference(&recombined, &original);
    assert!(difference <= TOLERANCE, "difference {difference}");
    // The main view alone is the 4:2:0 picture, which loses the checkerboard's chroma.
    assert!(max_difference(&subsampled, &original) > 50);
}

/// Forward transform of MS-RDPEGFX 3.3.8.3.1, written from the specification's matrix.
fn spec_yuv(pixel: &[u8]) -> [u8; 3] {
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(i32::from);
    let clamp = |value: i32| u8::try_from(value.clamp(0, 255)).expect("clamped to a byte");
    [
        clamp((54 * r + 183 * g + 18 * b) >> 8),
        clamp(((-29 * r - 99 * g + 128 * b) >> 8) + 128),
        clamp(((128 * r - 116 * g - 12 * b) >> 8) + 128),
    ]
}

/// Each auxiliary view sample is the 4:4:4 sample the specification's B4 to B9 formulas place
/// there. The picture is three macroblocks wide, so the AVC444v2 halves start at an odd macroblock.
// oracle: spec MS-RDPEGFX §3.3.8.3.2
// oracle: spec MS-RDPEGFX §3.3.8.3.3
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn auxiliary_views_follow_the_specification_layout(#[case] layout: Avc444Layout) {
    const W: usize = 48;
    const H: usize = 32;
    let mut rgba = Vec::with_capacity(W * H * 4);
    for i in 0..W * H {
        // Distinct, irregular colors, so a misplaced sample shows.
        let seed = u32::try_from(i).expect("index fits in u32").wrapping_mul(2_654_435_761);
        let [r, g, b, _] = seed.to_le_bytes();
        rgba.extend_from_slice(&[r, g, b, 0xFF]);
    }
    let yuv = |x: usize, y: usize| spec_yuv(&rgba[(y * W + x) * 4..]);
    let (u444, v444) = (|x, y| yuv(x, y)[1], |x, y| yuv(x, y)[2]);

    let picture = Yuv444Frame::from_rgba(&rgba, 48, 32).expect("picture");
    let (main, aux) = picture.split(layout).expect("views");
    for y in 0..H {
        let luma = main.luma_row(y).expect("main luma row");
        assert!((0..W).all(|x| luma[x] == yuv(x, y)[0]), "B1 row {y}");
    }

    let luma = |row| aux.luma_row(row).expect("auxiliary luma row");
    let (u, v) = (
        |row| aux.u_row(row).expect("auxiliary U row"),
        |row| aux.v_row(row).expect("auxiliary V row"),
    );
    match layout {
        Avc444Layout::V1 => {
            for macroblock in (0..H).step_by(16) {
                for y in 0..8 {
                    for x in 0..W {
                        assert_eq!(luma(macroblock + y)[x], u444(x, macroblock + 2 * y + 1), "B4");
                        assert_eq!(luma(macroblock + 8 + y)[x], v444(x, macroblock + 2 * y + 1), "B5");
                    }
                }
            }
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    assert_eq!(u(y)[x], u444(2 * x + 1, 2 * y), "B6");
                    assert_eq!(v(y)[x], v444(2 * x + 1, 2 * y), "B7");
                }
            }
        }
        Avc444Layout::V2 => {
            for y in 0..H {
                for x in 0..W / 2 {
                    assert_eq!(luma(y)[x], u444(2 * x + 1, y), "B4");
                    assert_eq!(luma(y)[W / 2 + x], v444(2 * x + 1, y), "B5");
                }
            }
            for y in 0..H / 2 {
                for x in 0..W / 4 {
                    assert_eq!(u(y)[x], u444(4 * x, 2 * y + 1), "B6");
                    assert_eq!(u(y)[W / 4 + x], v444(4 * x, 2 * y + 1), "B7");
                    assert_eq!(v(y)[x], u444(4 * x + 2, 2 * y + 1), "B8");
                    assert_eq!(v(y)[W / 4 + x], v444(4 * x + 2, 2 * y + 1), "B9");
                }
            }
        }
    }
}

/// Views packed straight from the specification's B1 to B9 formulas, with each 2x2 chroma
/// average in the main view, recombine into the original picture.
// oracle: spec MS-RDPEGFX §3.3.8.3.2
// oracle: spec MS-RDPEGFX §3.3.8.3.3
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn views_packed_from_the_specification_recombine(#[case] layout: Avc444Layout) {
    const W: usize = 48;
    const H: usize = 32;
    let original = checkerboard_of(0, W, H);
    let yuv: Vec<[u8; 3]> = original.chunks_exact(4).map(spec_yuv).collect();
    let at = |x: usize, y: usize| yuv[y * W + x];
    let (u444, v444) = (|x, y| at(x, y)[1], |x, y| at(x, y)[2]);
    let average = |plane: usize, x: usize, y: usize| {
        let sum: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .iter()
            .map(|(dx, dy)| u32::from(at(2 * x + dx, 2 * y + dy)[plane]))
            .sum();
        u8::try_from((sum + 2) / 4).expect("average of bytes")
    };

    let (half_w, half_h) = (W / 2, H / 2);
    let main_y: Vec<u8> = (0..H)
        .flat_map(|y| (0..W).map(move |x| (x, y)))
        .map(|(x, y)| at(x, y)[0])
        .collect();
    let main_u: Vec<u8> = (0..half_h)
        .flat_map(|y| (0..half_w).map(move |x| (x, y)))
        .map(|(x, y)| average(1, x, y))
        .collect();
    let main_v: Vec<u8> = (0..half_h)
        .flat_map(|y| (0..half_w).map(move |x| (x, y)))
        .map(|(x, y)| average(2, x, y))
        .collect();

    let (mut aux_y, mut aux_u, mut aux_v) = (vec![0; W * H], vec![0; half_w * half_h], vec![0; half_w * half_h]);
    match layout {
        Avc444Layout::V1 => {
            for macroblock in (0..H).step_by(16) {
                for y in 0..8 {
                    for x in 0..W {
                        aux_y[(macroblock + y) * W + x] = u444(x, macroblock + 2 * y + 1);
                        aux_y[(macroblock + 8 + y) * W + x] = v444(x, macroblock + 2 * y + 1);
                    }
                }
            }
            for y in 0..half_h {
                for x in 0..half_w {
                    aux_u[y * half_w + x] = u444(2 * x + 1, 2 * y);
                    aux_v[y * half_w + x] = v444(2 * x + 1, 2 * y);
                }
            }
        }
        Avc444Layout::V2 => {
            for y in 0..H {
                for x in 0..half_w {
                    aux_y[y * W + x] = u444(2 * x + 1, y);
                    aux_y[y * W + half_w + x] = v444(2 * x + 1, y);
                }
            }
            for y in 0..half_h {
                for x in 0..W / 4 {
                    aux_u[y * half_w + x] = u444(4 * x, 2 * y + 1);
                    aux_u[y * half_w + W / 4 + x] = v444(4 * x, 2 * y + 1);
                    aux_v[y * half_w + x] = u444(4 * x + 2, 2 * y + 1);
                    aux_v[y * half_w + W / 4 + x] = v444(4 * x + 2, 2 * y + 1);
                }
            }
        }
    }

    let (w16, h16) = (u16::try_from(W).expect("width"), u16::try_from(H).expect("height"));
    let main = Yuv420Frame::new(w16, h16, main_y, W, main_u, main_v, half_w).expect("main view");
    let aux = Yuv420Frame::new(w16, h16, aux_y, W, aux_u, aux_v, half_w).expect("auxiliary view");
    let everything = ExclusiveRectangle {
        left: 0,
        top: 0,
        right: w16,
        bottom: h16,
    };
    let mut combined = Yuv444Frame::new(w16, h16);
    combined.apply_main_view(&main, core::slice::from_ref(&everything));
    combined.apply_auxiliary_view(layout, &aux, core::slice::from_ref(&everything));

    let difference = max_difference(&combined.to_rgba(&everything), &original);
    assert!(difference <= TOLERANCE, "difference {difference}");
}

/// The bytes a picture is charged for match the bytes it holds, across macroblock edges.
// oracle: mutant allocation_size and allocated_bytes disagreeing, leaking or over-crediting the budget
#[test]
fn a_picture_holds_exactly_its_allocation_size() {
    let sizes = (0..=33).flat_map(|w| (0..=33).map(move |h| (w, h)));
    for (width, height) in sizes.chain([(u16::MAX, 1), (1, u16::MAX)]) {
        assert_eq!(
            Yuv444Frame::new(width, height).allocated_bytes(),
            Yuv444Frame::allocation_size(width, height),
            "{width}x{height}"
        );
    }
}

/// Every pixel of a 4:2:0 picture converts with the reverse transform, odd edges included.
// oracle: spec MS-RDPEGFX §3.3.8.3.1, evaluated a pixel at a time
#[rstest]
#[case::empty(0, 0)]
#[case::no_columns(0, 3)]
#[case::no_rows(3, 0)]
#[case::one_pixel(1, 1)]
#[case::one_pair(2, 2)]
#[case::odd_by_odd(5, 3)]
#[case::odd_by_even(5, 4)]
#[case::even_by_odd(16, 9)]
#[case::wide_odd(33, 17)]
fn a_yuv420_picture_converts_pixel_by_pixel(#[case] width: u16, #[case] height: u16) {
    let clamp = |value: i32| u8::try_from(value.clamp(0, 255)).expect("clamped");
    let (w, h) = (usize::from(width), usize::from(height));
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let byte = |i: usize, k: usize| u8::try_from((i * k + k) % 256).expect("byte");
    let y: Vec<u8> = (0..w * h).map(|i| byte(i, 37)).collect();
    let u: Vec<u8> = (0..cw * ch).map(|i| byte(i, 91)).collect();
    let v: Vec<u8> = (0..cw * ch).map(|i| byte(i, 53)).collect();
    let picture = Yuv420Frame::new(width, height, y.clone(), w, u.clone(), v.clone(), cw).expect("picture");

    let mut expected = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        for col in 0..w {
            let luma = 256 * i32::from(y[row * w + col]);
            let cu = i32::from(u[row / 2 * cw + col / 2]) - 128;
            let cv = i32::from(v[row / 2 * cw + col / 2]) - 128;
            expected.extend_from_slice(&[
                clamp((luma + 403 * cv) >> 8),
                clamp((luma - 48 * cu - 120 * cv) >> 8),
                clamp((luma + 475 * cu) >> 8),
                0xFF,
            ]);
        }
    }
    assert_eq!(picture.to_rgba().data(), expected.as_slice());
}

// oracle: property round-trip
#[test]
fn a_converted_picture_reads_back_unchanged() {
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let difference = max_difference(&picture.to_rgba(&full_rect()), &original);
    assert!(difference <= TOLERANCE, "difference {difference}");
}

/// A picture size, and a rectangle that may be empty or reach past the picture.
fn picture_and_rectangle() -> impl Strategy<Value = (u16, u16, ExclusiveRectangle)> {
    (1u16..=33, 1u16..=33).prop_flat_map(|(width, height)| {
        let columns = (0..=width + 2, 0..=width + 2);
        let rows = (0..=height + 2, 0..=height + 2);
        (Just(width), Just(height), columns, rows).prop_map(|(width, height, columns, rows)| {
            let rect = ExclusiveRectangle {
                left: columns.0.min(columns.1),
                top: rows.0.min(rows.1),
                right: columns.0.max(columns.1),
                bottom: rows.0.max(rows.1),
            };
            (width, height, rect)
        })
    })
}

/// A checkerboard every pixel of which survives the round trip, whatever its sides.
///
/// When both sides are odd, the bottom-right pixel shares its chroma block with three neutral padding samples.
/// A colored pixel there can differ from the block's average by less than the reverse chroma filter of
/// [MS-RDPEGFX] 3.3.8.3.2 ("YUV420p Stream Combination for YUV444 mode") undoes, and would keep the average.
/// That pixel is gray instead, which is the average.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn recoverable_checkerboard(seed: usize, width: usize, height: usize) -> Vec<u8> {
    let mut rgba = checkerboard_of(seed, width, height);
    if width % 2 == 1 && height % 2 == 1 {
        let corner = rgba.len() - 4;
        rgba[corner..corner + 3].fill(128);
    }
    rgba
}

proptest! {
    /// A rectangle reads back the part of it that is inside the picture.
    // oracle: property round-trip
    #[test]
    fn a_rectangle_of_a_converted_picture_reads_back_unchanged(
        (width, height, rect) in picture_and_rectangle(),
        seed in 0usize..4,
    ) {
        let original = recoverable_checkerboard(seed, usize::from(width), usize::from(height));
        let picture = Yuv444Frame::from_rgba(&original, width, height).expect("picture");
        let columns = usize::from(rect.left.min(width)) * 4..usize::from(rect.right.min(width)) * 4;
        let expected: Vec<u8> = original
            .chunks_exact(usize::from(width) * 4)
            .take(usize::from(rect.bottom))
            .skip(usize::from(rect.top))
            .flat_map(|row| &row[columns.clone()])
            .copied()
            .collect();

        let difference = max_difference(&picture.to_rgba(&rect), &expected);

        prop_assert!(difference <= TOLERANCE, "difference {}", difference);
    }
}

// oracle: spec MS-RDPEGFX §3.3.8.3.2
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn a_main_view_keeps_luma_outside_its_rectangles(#[case] layout: Avc444Layout) {
    let mut session = Session::new();
    let (main, auxiliary) = Yuv444Frame::from_rgba(&gray(100), WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let everything = [region(0, WIDTH)];
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &everything),
        Some((&auxiliary, &everything)),
    );

    // The main rectangle and the auxiliary rectangle split the first 2x2 block.
    let (main, auxiliary) = Yuv444Frame::from_rgba(&gray(200), WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &[rect_region(1, 0, 2, 1)]),
        Some((&auxiliary, &[rect_region(0, 0, 1, 1)])),
    );

    let pixel = |x: usize| &session.canvas[x * 4..x * 4 + 3];
    assert!(max_difference(pixel(0), &[100; 3]) <= TOLERANCE, "{:?}", pixel(0));
    assert!(max_difference(pixel(1), &[200; 3]) <= TOLERANCE, "{:?}", pixel(1));
}

// oracle: mutant the AVC444 picture allocated outside the compositor budget
#[test]
fn avc444_on_a_surface_the_compositor_refused_is_dropped() {
    use ironrdp_egfx::pdu::{
        Avc420BitmapStream, Avc444BitmapStream, CapabilitiesConfirmPdu, CapabilitiesV107Flags, Codec1Type,
        CreateSurfacePdu, PixelFormat, QuantQuality, WireToSurface1Pdu,
    };

    struct ClientSink;
    impl ironrdp_egfx::client::GraphicsPipelineHandler for ClientSink {}
    let send = |client: &mut GraphicsPipelineClient, pdu: &GfxPdu| {
        let encoded = encode_vec(pdu).expect("encode PDU");
        client.process(0, &wrap_uncompressed(&encoded))
    };

    let mut client = GraphicsPipelineClient::new(Box::new(ClientSink), Some(Box::new(PlaneDecoder)));
    let confirm = CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::empty(),
    });
    send(&mut client, &GfxPdu::CapabilitiesConfirm(confirm)).expect("confirm");
    // A 1 GiB canvas exceeds the compositor budget, so the surface has no pixels.
    let create = CreateSurfacePdu {
        surface_id: 1,
        width: 16384,
        height: 16384,
        pixel_format: PixelFormat::XRgb,
    };
    send(&mut client, &GfxPdu::CreateSurface(create)).expect("create surface");

    let (main, _) = Yuv444Frame::from_rgba(&gray(100), WIDTH, HEIGHT)
        .expect("picture")
        .split(Avc444Layout::V1)
        .expect("views");
    let data = pack(&main);
    let rect = full_rect();
    let stream = Avc444BitmapStream {
        encoding: Encoding::LUMA,
        stream1: Avc420BitmapStream {
            rectangles: vec![rect.clone()],
            quant_qual_vals: vec![QuantQuality {
                quantization_parameter: 22,
                progressive: false,
                quality: 100,
            }],
            data: &data,
        },
        stream2: None,
    };
    let wire = WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc444,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: rect,
        bitmap_data: encode_vec(&stream).expect("encode AVC444 stream"),
    };
    send(&mut client, &GfxPdu::WireToSurface1(wire)).expect("the session survives");
    assert_eq!(client.dropped_updates(), 1);
}

// oracle: mutant AVC444 sets dropped or not negotiated with a YUV decoder
#[test]
fn the_client_negotiates_avc444_with_a_yuv_decoder() {
    let session = Session::new();
    assert!(
        matches!(
            session.client.negotiated_capabilities(),
            Some(CapabilitySet::V10_7 { .. })
        ),
        "negotiated {:?}",
        session.client.negotiated_capabilities()
    );
    assert!(session.client.codec_capabilities().avc444);
    assert!(session.server.supports_avc444());
}

// oracle: spec MS-RDPEGFX §2.2.4.5
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn luma_and_chroma_round_trip_through_the_server(#[case] layout: Avc444Layout) {
    let mut session = Session::new();
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let (main, auxiliary) = picture.split(layout).expect("views");
    let regions = [region(0, WIDTH)];

    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );

    let difference = max_difference(&session.canvas, &original);
    assert!(difference <= TOLERANCE, "difference {difference}");
}

// oracle: spec MS-RDPEGFX §2.2.4.6
#[test]
fn a_chroma_update_completes_an_earlier_luma_update() {
    let layout = Avc444Layout::V2;
    let mut session = Session::new();
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let (main, auxiliary) = picture.split(layout).expect("views");
    let regions = [region(0, WIDTH)];

    session.send(layout, Encoding::LUMA, (&main, &regions), None);
    assert!(
        max_difference(&session.canvas, &original) > 50,
        "a luma subframe alone paints the 4:2:0 picture"
    );

    session.send(layout, Encoding::CHROMA, (&auxiliary, &regions), None);
    assert!(max_difference(&session.canvas, &original) <= TOLERANCE);
}

/// A reset keeps the surface and its picture, so a chroma update after it completes the luma
/// update before it.
// oracle: spec MS-RDPEGFX §3.3.5.14 (a reset resizes only the Graphics Output Buffer) and §2.2.4.6
#[test]
fn a_chroma_update_after_a_reset_completes_the_luma_update_before_it() {
    let layout = Avc444Layout::V2;
    let mut session = Session::new();
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let (main, auxiliary) = picture.split(layout).expect("views");
    let regions = [region(0, WIDTH)];

    session.send(layout, Encoding::LUMA, (&main, &regions), None);
    let reset = GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: u32::from(WIDTH),
        height: u32::from(HEIGHT),
        monitors: vec![],
    });
    session
        .client
        .process(0, &wrap_uncompressed(&encode_vec(&reset).expect("encodable PDU")))
        .expect("client takes the reset");
    session.send(layout, Encoding::CHROMA, (&auxiliary, &regions), None);

    assert!(max_difference(&session.canvas, &original) <= TOLERANCE);
    assert_eq!(session.client.dropped_updates(), 0);
}

// oracle: spec MS-RDPEGFX §3.3.8.3.2
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn an_update_only_paints_its_region_rectangles(#[case] layout: Avc444Layout) {
    let mut session = Session::new();
    let first = checkerboard(0);
    let (main, auxiliary) = Yuv444Frame::from_rgba(&first, WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let everything = [region(0, WIDTH)];
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &everything),
        Some((&auxiliary, &everything)),
    );

    let second = checkerboard(1);
    let (main, auxiliary) = Yuv444Frame::from_rgba(&second, WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let left = [region(0, 16)];
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &left),
        Some((&auxiliary, &left)),
    );

    let row_bytes = usize::from(WIDTH) * 4;
    for (row, (painted, (first, second))) in session
        .canvas
        .chunks_exact(row_bytes)
        .zip(first.chunks_exact(row_bytes).zip(second.chunks_exact(row_bytes)))
        .enumerate()
    {
        let (painted_left, painted_right) = painted.split_at(16 * 4);
        assert!(
            max_difference(painted_left, &second[..16 * 4]) <= TOLERANCE,
            "row {row} left of the region edge shows the second picture"
        );
        assert!(
            max_difference(painted_right, &first[16 * 4..]) <= TOLERANCE,
            "row {row} right of the region edge keeps the first picture"
        );
    }
}

/// A chroma-only update to a surface with no picture yet has no luma to refine, so it paints
/// nothing rather than chroma over black.
// oracle: mutant decode_avc444 creating the surface's picture for a chroma-only update
#[test]
fn a_chroma_update_without_an_earlier_luma_update_paints_nothing() {
    let layout = Avc444Layout::V2;
    let mut session = Session::new();
    let picture = Yuv444Frame::from_rgba(&checkerboard(0), WIDTH, HEIGHT).expect("picture");
    let (_, auxiliary) = picture.split(layout).expect("views");
    let untouched = session.canvas.clone();

    session.send(layout, Encoding::CHROMA, (&auxiliary, &[region(0, WIDTH)]), None);

    assert_eq!(session.canvas, untouched);
    assert_eq!(session.client.dropped_updates(), 1);
}

/// Both views describe one picture, so views of two sizes are two pictures, and the update is
/// dropped whole, main view included. The sizes differ in height alone.
// oracle: mutant decode_avc444 applying a main view whose auxiliary view has another size
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn views_of_different_sizes_are_dropped(#[case] layout: Avc444Layout) {
    let mut session = Session::new();
    let (main, _) = Yuv444Frame::from_rgba(&checkerboard(0), WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let (_, auxiliary) = Yuv444Frame::from_rgba(&checkerboard_of(0, 48, 16), 48, 16)
        .expect("shorter picture")
        .split(layout)
        .expect("shorter views");
    let untouched = session.canvas.clone();
    let regions = [region(0, WIDTH)];

    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );

    assert_eq!(session.canvas, untouched);
    assert_eq!(session.client.dropped_updates(), 1);
}

// oracle: spec MS-RDPEGFX §2.2.3.3
#[test]
fn a_decoder_without_yuv_planes_advertises_no_avc444() {
    /// A decoder that only returns RGBA.
    struct RgbaDecoder;
    impl H264Decoder for RgbaDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Ok(DecodedFrame::new(vec![0; 16 * 16 * 4], 16, 16))
        }
    }
    struct ClientSink;
    impl ironrdp_egfx::client::GraphicsPipelineHandler for ClientSink {}

    let mut client = GraphicsPipelineClient::new(Box::new(ClientSink), Some(Box::new(RgbaDecoder)));
    let advertised = client.start(0).expect("client start");
    let advertised = bytes(&advertised[0]);
    let mut cursor = ironrdp_core::ReadCursor::new(&advertised);
    let GfxPdu::CapabilitiesAdvertise(caps) = ironrdp_core::decode_cursor(&mut cursor).expect("advertisement") else {
        panic!("expected a capabilities advertisement");
    };
    let versions: Vec<_> = caps.0.iter().map(|cap| cap.version).collect();
    assert_eq!(
        versions,
        [
            ironrdp_egfx::pdu::CapabilityVersion::V8_1,
            ironrdp_egfx::pdu::CapabilityVersion::V8
        ]
    );
}

// ============================================================================
// Asynchronous decoders
// ============================================================================

// oracle: mutant AVC444 sets dropped for a decoder whose submitted pictures are YUV planes
#[test]
fn the_client_negotiates_avc444_with_an_asynchronous_yuv_decoder() {
    let (session, _) = Session::asynchronous();
    assert!(
        matches!(
            session.client.negotiated_capabilities(),
            Some(CapabilitySet::V10_7 { .. })
        ),
        "negotiated {:?}",
        session.client.negotiated_capabilities()
    );
    assert!(session.client.codec_capabilities().avc444);
    assert!(session.server.supports_avc444());
}

/// Both views go to the decoder as the update arrives; the update paints, and its frame is
/// acknowledged, once both pictures are out.
// oracle: spec MS-RDPEGFX §3.3.8.3.2
// oracle: spec MS-RDPEGFX §2.2.2.13 (the client acknowledges a frame once its commands are decoded)
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn views_decoded_asynchronously_recombine(#[case] layout: Avc444Layout) {
    let (mut session, planes) = Session::asynchronous();
    let original = checkerboard(0);
    let picture = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT).expect("picture");
    let (main, auxiliary) = picture.split(layout).expect("views");
    let regions = [region(0, WIDTH)];
    let untouched = session.canvas.clone();
    let in_flight = session.server.frames_in_flight();

    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );
    assert_eq!(planes.pending(), 2, "both views are submitted at once");
    assert_eq!(session.canvas, untouched, "nothing paints before the pictures are out");
    assert_eq!(session.server.frames_in_flight(), in_flight + 1);

    planes.return_all();
    session.poll();
    let difference = max_difference(&session.canvas, &original);
    assert!(difference <= TOLERANCE, "difference {difference}");
    assert_eq!(session.server.frames_in_flight(), in_flight);
}

/// The main view alone does not paint: its auxiliary view completes the update first.
// oracle: mutant painting an AVC444 update as soon as its main view is out
#[test]
fn an_update_waits_for_both_of_its_views() {
    let layout = Avc444Layout::V2;
    let (mut session, planes) = Session::asynchronous();
    let original = checkerboard(0);
    let (main, auxiliary) = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let regions = [region(0, WIDTH)];
    let untouched = session.canvas.clone();

    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );
    planes.return_next();
    session.poll();
    assert_eq!(session.canvas, untouched);

    planes.return_next();
    session.poll();
    assert!(max_difference(&session.canvas, &original) <= TOLERANCE);
}

/// A failed main view drops its whole update, the auxiliary view included, and the next
/// update's views still pair with their own sub-streams.
// oracle: mutant applying an auxiliary view whose main view failed
// oracle: mutant pairing a later update's views with an earlier update's leftover picture
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn a_failed_view_drops_its_update_and_the_next_one_paints(#[case] layout: Avc444Layout) {
    let (mut session, planes) = Session::asynchronous();
    let regions = [region(0, WIDTH)];
    let untouched = session.canvas.clone();
    let (main, auxiliary) = Yuv444Frame::from_rgba(&checkerboard(0), WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );
    planes.fail_next();
    planes.return_next();
    session.poll();
    assert_eq!(session.canvas, untouched);
    assert_eq!(session.client.dropped_updates(), 1);

    let second = checkerboard(1);
    let (main, auxiliary) = Yuv444Frame::from_rgba(&second, WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );
    planes.return_all();
    session.poll();
    assert!(max_difference(&session.canvas, &second) <= TOLERANCE);
    assert_eq!(session.client.dropped_updates(), 1);
}

/// A browser that converts some pictures itself returns the main view as RGBA. It paints as
/// returned, the 4:2:0 picture, and the auxiliary view's chroma is dropped, not the update.
// oracle: mutant dropping an AVC444 update whose main view came back as RGBA
#[test]
fn a_main_view_returned_as_rgba_paints_as_returned() {
    let layout = Avc444Layout::V1;
    let (mut session, planes) = Session::asynchronous();
    let original = checkerboard(0);
    let (main, auxiliary) = Yuv444Frame::from_rgba(&original, WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let regions = [region(0, WIDTH)];

    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );
    planes.return_next_as_rgba();
    planes.return_next();
    session.poll();

    let padded = main.to_rgba();
    let padded_row = usize::try_from(padded.width()).expect("width") * 4;
    let row = usize::from(WIDTH) * 4;
    let expected: Vec<u8> = padded
        .data()
        .chunks_exact(padded_row)
        .take(usize::from(HEIGHT))
        .flat_map(|pixels| pixels[..row].iter().copied())
        .collect();
    assert_eq!(session.canvas, expected);
    assert!(max_difference(&session.canvas, &original) > 50, "the chroma is 4:2:0");
    assert_eq!(session.client.dropped_updates(), 0);
}

/// A later frame waits behind an AVC444 update whose views are still decoding, so it paints
/// over the update rather than under it.
// oracle: mutant painting commands that follow an AVC444 update before its views are out
#[test]
fn a_later_frame_paints_after_the_views_before_it() {
    let layout = Avc444Layout::V2;
    let (mut session, planes) = Session::asynchronous();
    let (main, auxiliary) = Yuv444Frame::from_rgba(&checkerboard(0), WIDTH, HEIGHT)
        .expect("picture")
        .split(layout)
        .expect("views");
    let regions = [region(0, WIDTH)];
    let untouched = session.canvas.clone();
    session.send(
        layout,
        Encoding::LUMA_AND_CHROMA,
        (&main, &regions),
        Some((&auxiliary, &regions)),
    );

    let surface_id = session.surface_id;
    session
        .server
        .send_uncompressed_frame(surface_id, &gray(90), WIDTH, HEIGHT, 0)
        .expect("the server sends the frame");
    session.flush();
    assert_eq!(session.canvas, untouched);

    planes.return_all();
    session.poll();
    assert_eq!(session.canvas, gray(90));
}

// oracle: mutant the pipeline allocates a picture per decode, or hands both AVC444 views one buffer
#[rstest]
#[case::avc444(Avc444Layout::V1)]
#[case::avc444v2(Avc444Layout::V2)]
fn avc444_views_decode_into_two_reused_pictures(#[case] layout: Avc444Layout) {
    let log = PlaneLog::default();
    let mut session = Session::with_decoder(Box::new(ReusingDecoder(Arc::clone(&log))));
    let regions = [region(0, WIDTH)];

    let mut last = Vec::new();
    for seed in 0..3 {
        last = checkerboard(seed);
        let (main, auxiliary) = Yuv444Frame::from_rgba(&last, WIDTH, HEIGHT)
            .expect("picture")
            .split(layout)
            .expect("views");
        session.send(
            layout,
            Encoding::LUMA_AND_CHROMA,
            (&main, &regions),
            Some((&auxiliary, &regions)),
        );
    }

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 6, "a main and an auxiliary decode per frame");
    let main_planes: Vec<_> = log.iter().step_by(2).collect();
    let auxiliary_planes: Vec<_> = log.iter().skip(1).step_by(2).collect();
    for planes in [&main_planes, &auxiliary_planes] {
        // A view's planes are the ones its previous decode wrote, so none is reallocated.
        assert!(planes.windows(2).all(|pair| pair[0].1 == pair[1].0), "{planes:?}");
    }
    assert_ne!(main_planes[0].1, auxiliary_planes[0].1, "the views share a buffer");
    // Reuse must not smear the previous picture into the next.
    let difference = max_difference(&session.canvas, &last);
    assert!(difference <= TOLERANCE, "difference {difference}");
}

// oracle: mutant the AVC420 scratch picture is dropped or painted before the decode
#[test]
fn avc420_decodes_into_one_reused_picture() {
    let log = PlaneLog::default();
    let mut session = Session::with_decoder(Box::new(ReusingDecoder(Arc::clone(&log))));
    let regions = [region(0, WIDTH)];

    for level in [60, 120, 180] {
        let yuv = Yuv444Frame::from_rgba(&gray(level), WIDTH, HEIGHT).expect("picture");
        let (main, _) = yuv.split(Avc444Layout::V1).expect("views");
        session
            .server
            .try_send_avc420_frame(session.surface_id, &pack(&main), &regions, 0)
            .expect("the server queues the frame");
        session.flush();
        let difference = max_difference(&session.canvas, &gray(level));
        assert!(difference <= TOLERANCE, "level {level}: difference {difference}");
    }

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3);
    assert!(log.windows(2).all(|pair| pair[0].1 == pair[1].0), "{log:?}");
}

// oracle: mutant the default decode_yuv420_into ignores the decoder's picture
#[test]
fn the_default_decode_yuv420_into_returns_the_decoded_picture() {
    let (main, _) = Yuv444Frame::from_rgba(&gray(77), WIDTH, HEIGHT)
        .expect("picture")
        .split(Avc444Layout::V1)
        .expect("views");
    let mut out = Yuv420Frame::default();

    PlaneDecoder.decode_yuv420_into(&pack(&main), &mut out).expect("decode");

    assert_eq!((out.width(), out.height()), (main.width(), main.height()));
    assert_eq!(out.to_rgba().data(), main.to_rgba().data());
    assert!(PlaneDecoder.decode_yuv420_into(&[0], &mut out).is_err());
}
