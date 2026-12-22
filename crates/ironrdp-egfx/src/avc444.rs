//! AVC444 and AVC444v2 view combination
//!
//! An AVC444 picture travels as two YUV 4:2:0 pictures decoded by one H.264 decoder
//! ([MS-RDPEGFX] 2.2.4.5, "RFX_AVC444_BITMAP_STREAM"): the main view carries luma and
//! subsampled chroma, and the auxiliary view carries the remaining chroma samples.
//! [`Yuv444Frame`] holds the combined picture of one surface. A luma-only or chroma-only
//! update combines with what earlier updates left, as [MS-RDPEGFX] 3.3.8.3.2 ("YUV420p
//! Stream Combination for YUV444 mode") and 3.3.8.3.3 ("YUV420p Stream Combination for
//! YUV444v2 mode") require.
//!
//! The same type splits a picture into the two views on the encoding side.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::decode::{DecoderResult, Yuv420Frame};

/// Pixel alignment of H.264 macroblocks, to which views are padded.
const MACROBLOCK: usize = 16;

/// Largest change the reverse chroma filter may make before it is applied ([MS-RDPEGFX] 3.3.8.3.2).
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
const REVERSE_FILTER_THRESHOLD: i16 = 30;

/// Pixels converted to RGBA at once, so that the compiler can use vector instructions.
const STEP: usize = 16;

/// How the auxiliary view packs the chroma samples the main view leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Avc444Layout {
    /// `RFX_AVC444_BITMAP_STREAM`: odd chroma rows interleaved per macroblock ([MS-RDPEGFX] 3.3.8.3.2).
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    V1,
    /// `RFX_AVC444V2_BITMAP_STREAM`: odd chroma columns side by side ([MS-RDPEGFX] 3.3.8.3.3).
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    V2,
}

/// A YUV 4:4:4 picture in the MS-RDPEGFX color space
///
/// The planes are padded to whole macroblocks.
/// Between the reverse chroma filter's inputs, the even-row, even-column chroma sample holds
/// the main view's subsampled value, and the filter runs when the picture is converted to RGBA.
#[derive(Clone)]
pub struct Yuv444Frame {
    width: u16,
    height: u16,
    /// Bytes per plane row, `width` rounded up to a whole macroblock.
    stride: usize,
    /// INVARIANT: `y`, `u` and `v` are `stride * rows` bytes, and `rows` is `height` rounded up to a whole macroblock.
    rows: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Yuv444Frame {
    /// Creates a black picture.
    pub fn new(width: u16, height: u16) -> Self {
        let stride = usize::from(width).next_multiple_of(MACROBLOCK);
        let rows = usize::from(height).next_multiple_of(MACROBLOCK);
        let size = stride * rows;
        Self {
            width,
            height,
            stride,
            rows,
            y: vec![0; size],
            u: vec![128; size],
            v: vec![128; size],
        }
    }

    /// Converts tightly packed RGBA pixels with the forward transform of [MS-RDPEGFX] 3.3.8.3.1
    /// ("Color Conversion").
    ///
    /// Like a decoded picture, the even-row, even-column chroma samples hold their 2x2 block's
    /// average, which [`Self::to_rgba`] reverses.
    ///
    /// Returns `None` when `rgba` is shorter than `width * height * 4` bytes.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub fn from_rgba(rgba: &[u8], width: u16, height: u16) -> Option<Self> {
        let row_bytes = usize::from(width) * 4;
        if rgba.len() < row_bytes * usize::from(height) {
            return None;
        }
        let mut frame = Self::new(width, height);
        if row_bytes == 0 {
            return Some(frame);
        }
        for (row, pixels) in rgba.chunks_exact(row_bytes).take(usize::from(height)).enumerate() {
            let line = row * frame.stride;
            for (col, pixel) in pixels.chunks_exact(4).enumerate() {
                let (y, u, v) = rgb_to_yuv(pixel[0], pixel[1], pixel[2]);
                frame.y[line + col] = y;
                frame.u[line + col] = u;
                frame.v[line + col] = v;
            }
        }
        for row in (0..frame.rows).step_by(2) {
            for col in (0..frame.stride).step_by(2) {
                let at = row * frame.stride + col;
                let below = at + frame.stride;
                frame.u[at] = average(frame.u[at], frame.u[at + 1], frame.u[below], frame.u[below + 1]);
                frame.v[at] = average(frame.v[at], frame.v[at + 1], frame.v[below], frame.v[below + 1]);
            }
        }
        Some(frame)
    }

    /// Bytes [`Self::new`] allocates for a `width` by `height` picture.
    pub fn allocation_size(width: u16, height: u16) -> usize {
        let plane = usize::from(width).next_multiple_of(MACROBLOCK) * usize::from(height).next_multiple_of(MACROBLOCK);
        plane // Y
            + plane // U
            + plane // V
    }

    /// Bytes this picture holds.
    pub fn allocated_bytes(&self) -> usize {
        self.y.len() + self.u.len() + self.v.len()
    }

    /// Picture width in pixels.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Picture height in pixels.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Takes luma and subsampled chroma from a main view, within `rects`.
    ///
    /// Inside the rectangles the picture becomes the 4:2:0 picture of the view until an
    /// auxiliary view covers them, as for macroblocks in a received luma subframe. Luma is
    /// taken within the rectangles only; chroma for every 2x2 block they touch, since a
    /// block shares its subsampled value.
    pub fn apply_main_view(&mut self, view: &Yuv420Frame, rects: &[ExclusiveRectangle]) {
        for rect in rects {
            let Some(area) = self.chroma_block_area(rect) else {
                continue;
            };
            let luma_rows = usize::from(rect.top)..usize::from(rect.bottom.min(self.height));
            let luma_left = usize::from(rect.left);
            for row in area.top..area.bottom {
                let (Some(luma), Some(u), Some(v)) = (view.luma_row(row), view.u_row(row / 2), view.v_row(row / 2))
                else {
                    break;
                };
                let line = row * self.stride;
                let right = area.right.min(luma.len());
                if right <= area.left {
                    break;
                }
                let luma_right = right.min(usize::from(rect.right));
                if luma_rows.contains(&row) && luma_left < luma_right {
                    self.y[line + luma_left..line + luma_right].copy_from_slice(&luma[luma_left..luma_right]);
                }
                // INVARIANT: `area.left` is even, so pairs of columns line up with the subsampled chroma.
                let columns = line + area.left..line + right;
                double_samples(&mut self.u[columns.clone()], &u[area.left / 2..]);
                double_samples(&mut self.v[columns], &v[area.left / 2..]);
            }
        }
    }

    /// Takes the chroma samples the main view leaves out from an auxiliary view, within `rects`.
    ///
    /// The luma and subsampled chroma are the ones the main views left there.
    pub fn apply_auxiliary_view(&mut self, layout: Avc444Layout, view: &Yuv420Frame, rects: &[ExclusiveRectangle]) {
        for rect in rects {
            let Some(area) = self.chroma_block_area(rect) else {
                continue;
            };
            match layout {
                Avc444Layout::V1 => self.apply_auxiliary_v1(view, &area),
                Avc444Layout::V2 => self.apply_auxiliary_v2(view, &area),
            }
        }
    }

    /// Converts `rect` to tightly packed RGBA with the reverse transform of [MS-RDPEGFX]
    /// 3.3.8.3.1 ("Color Conversion"), after the reverse chroma filter of 3.3.8.3.2.
    ///
    /// `rect` is clipped to the picture.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub fn to_rgba(&self, rect: &ExclusiveRectangle) -> Vec<u8> {
        let mut rgba = Vec::new();
        self.to_rgba_into(rect, &mut rgba);
        rgba
    }

    /// Converts like [`Self::to_rgba`], into `rgba` so that its allocation can serve the next picture.
    pub fn to_rgba_into(&self, rect: &ExclusiveRectangle, rgba: &mut Vec<u8>) {
        let right = usize::from(rect.right.min(self.width));
        let bottom = usize::from(rect.bottom.min(self.height));
        let (left, top) = (usize::from(rect.left), usize::from(rect.top));
        if !(left < right && top < bottom) {
            rgba.clear();
            return;
        }
        let row_bytes = (right - left) * 4;
        rgba.resize(row_bytes * (bottom - top), 0);

        // The chroma filter works on whole 2x2 blocks.
        // INVARIANT: the blocks are inside the padded planes, because `stride` and `rows` are even.
        let blocks = left & !1..right.next_multiple_of(2);
        let shown = left - blocks.start..right - blocks.start;
        let mut filtered_u = vec![0; blocks.len()];
        let mut filtered_v = vec![0; blocks.len()];
        for (row, out) in (top..bottom).zip(rgba.chunks_exact_mut(row_bytes)) {
            let line = row * self.stride;
            let luma = &self.y[line + left..line + right];
            if row % 2 == 1 {
                let columns = line + left..line + right;
                yuv444_row_to_rgba(luma, &self.u[columns.clone()], &self.v[columns], out);
                continue;
            }
            let current = line + blocks.start..line + blocks.end;
            let below = current.start + self.stride..current.end + self.stride;
            reverse_filter_row(&self.u[current.clone()], &self.u[below.clone()], &mut filtered_u);
            reverse_filter_row(&self.v[current], &self.v[below], &mut filtered_v);
            yuv444_row_to_rgba(luma, &filtered_u[shown.clone()], &filtered_v[shown.clone()], out);
        }
    }

    /// Splits the picture into its main and auxiliary views.
    ///
    /// Both views cover the padded picture. The main view carries the average of each 2x2
    /// chroma block, held in its even-row, even-column sample, which the reverse chroma filter
    /// undoes.
    pub fn split(&self, layout: Avc444Layout) -> DecoderResult<(Yuv420Frame, Yuv420Frame)> {
        let (half_stride, half_rows) = (self.stride / 2, self.rows / 2);
        let mut main_u = vec![0; half_stride * half_rows];
        let mut main_v = vec![0; half_stride * half_rows];
        for row in 0..half_rows {
            for col in 0..half_stride {
                let at = 2 * row * self.stride + 2 * col;
                main_u[row * half_stride + col] = self.u[at];
                main_v[row * half_stride + col] = self.v[at];
            }
        }

        let mut aux_y = vec![0; self.stride * self.rows];
        let mut aux_u = vec![0; half_stride * half_rows];
        let mut aux_v = vec![0; half_stride * half_rows];
        match layout {
            Avc444Layout::V1 => {
                // B4 and B5: in each macroblock row, auxiliary luma rows 0 to 7 carry the odd U
                // rows and rows 8 to 15 the odd V rows.
                for aux_row in 0..self.rows {
                    let macroblock = aux_row - aux_row % MACROBLOCK;
                    let within = aux_row % MACROBLOCK;
                    let (plane, row) = if within < MACROBLOCK / 2 {
                        (&self.u, macroblock + 2 * within + 1)
                    } else {
                        (&self.v, macroblock + 2 * (within - MACROBLOCK / 2) + 1)
                    };
                    aux_y[aux_row * self.stride..][..self.stride]
                        .copy_from_slice(&plane[row * self.stride..][..self.stride]);
                }
                // B6 and B7: odd columns of even rows.
                for row in 0..half_rows {
                    for col in 0..half_stride {
                        let at = 2 * row * self.stride + 2 * col + 1;
                        aux_u[row * half_stride + col] = self.u[at];
                        aux_v[row * half_stride + col] = self.v[at];
                    }
                }
            }
            Avc444Layout::V2 => {
                // B4 and B5: odd U columns, then odd V columns.
                for row in 0..self.rows {
                    for col in 0..half_stride {
                        let at = row * self.stride + 2 * col + 1;
                        aux_y[row * self.stride + col] = self.u[at];
                        aux_y[row * self.stride + half_stride + col] = self.v[at];
                    }
                }
                // B6 to B9: every other even column of odd rows.
                let quarter_stride = self.stride / 4;
                for row in 0..half_rows {
                    for col in 0..quarter_stride {
                        let at = (2 * row + 1) * self.stride + 4 * col;
                        let out = row * half_stride + col;
                        aux_u[out] = self.u[at];
                        aux_u[out + quarter_stride] = self.v[at];
                        aux_v[out] = self.u[at + 2];
                        aux_v[out + quarter_stride] = self.v[at + 2];
                    }
                }
            }
        }

        let (width, height) = self.padded_size()?;
        let main = Yuv420Frame::new(width, height, self.y.clone(), self.stride, main_u, main_v, half_stride)?;
        let aux = Yuv420Frame::new(width, height, aux_y, self.stride, aux_u, aux_v, half_stride)?;
        Ok((main, aux))
    }

    fn apply_auxiliary_v1(&mut self, view: &Yuv420Frame, area: &Area) {
        for row in area.top..area.bottom {
            let line = row * self.stride;
            if row % 2 == 1 {
                // B4 and B5: the whole odd row comes from one auxiliary luma row, U from the first
                // half of its macroblock row and V from the second.
                let u_row = row - row % MACROBLOCK + (row % MACROBLOCK) / 2;
                let (Some(u), Some(v)) = (view.luma_row(u_row), view.luma_row(u_row + MACROBLOCK / 2)) else {
                    continue;
                };
                let right = area.right.min(u.len());
                if right <= area.left {
                    continue;
                }
                self.u[line + area.left..line + right].copy_from_slice(&u[area.left..right]);
                self.v[line + area.left..line + right].copy_from_slice(&v[area.left..right]);
            } else {
                // B6 and B7: odd columns of even rows.
                let (Some(u), Some(v)) = (view.u_row(row / 2), view.v_row(row / 2)) else {
                    continue;
                };
                let columns = line + area.left..line + area.right;
                fill_odd_samples(&mut self.u[columns.clone()], u.get(area.left / 2..).unwrap_or_default());
                fill_odd_samples(&mut self.v[columns], v.get(area.left / 2..).unwrap_or_default());
            }
        }
    }

    fn apply_auxiliary_v2(&mut self, view: &Yuv420Frame, area: &Area) {
        let half_width = v2_view_width(view) / 2;
        let quarter_width = half_width / 2;
        for row in area.top..area.bottom {
            let line = row * self.stride;
            // B4 and B5: odd columns, U on the left half of the auxiliary luma row and V on the right.
            if let Some(luma) = view.luma_row(row) {
                let columns = line + area.left..line + area.right;
                let u = luma.get(area.left / 2..).unwrap_or_default();
                let v = luma.get(half_width + area.left / 2..).unwrap_or_default();
                // U and V share the row, so a row too short for V ends both.
                fill_odd_samples(&mut self.u[columns.clone()], &u[..v.len()]);
                fill_odd_samples(&mut self.v[columns], v);
            }
            if row % 2 == 0 {
                continue;
            }
            // B6 to B9: even columns of odd rows, multiples of four from the auxiliary U plane and
            // the others from the auxiliary V plane, each with U on the left and V on the right.
            let (Some(first), Some(second)) = (view.u_row(row / 2), view.v_row(row / 2)) else {
                continue;
            };
            let columns = line + area.left..line + area.right;
            let v = [first, second].map(|row| row.get(quarter_width..).unwrap_or_default());
            let u = [&first[..v[0].len()], &second[..v[1].len()]];
            fill_even_samples(&mut self.u[columns.clone()], area.left, u);
            fill_even_samples(&mut self.v[columns], area.left, v);
        }
    }

    /// The part of `rect` inside the picture, widened to whole 2x2 chroma blocks.
    ///
    /// INVARIANT: the returned area is within `stride` columns and `rows` rows.
    fn chroma_block_area(&self, rect: &ExclusiveRectangle) -> Option<Area> {
        let left = usize::from(rect.left) & !1;
        let top = usize::from(rect.top) & !1;
        let right = usize::from(rect.right.min(self.width)).next_multiple_of(2);
        let bottom = usize::from(rect.bottom.min(self.height)).next_multiple_of(2);
        (left < right && top < bottom).then_some(Area {
            left,
            top,
            right,
            bottom,
        })
    }

    fn padded_size(&self) -> DecoderResult<(u16, u16)> {
        let (Ok(width), Ok(height)) = (u16::try_from(self.stride), u16::try_from(self.rows)) else {
            return Err(crate::decode::DecoderError::msg(
                "padded AVC444 picture exceeds 65535 pixels",
            ));
        };
        Ok((width, height))
    }
}

impl core::fmt::Debug for Yuv444Frame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Yuv444Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A pixel rectangle with exclusive `right` and `bottom`.
struct Area {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

/// The view width W of [MS-RDPEGFX] 3.3.8.3.3, which places V after U in AVC444v2 auxiliary rows.
///
/// Coded H.264 pictures are whole macroblocks wide, and some decoders report the width after
/// cropping, so the decoded width is rounded up to a whole macroblock.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
// UNTESTED: that Windows servers place V at the coded picture width over two. The tests split
// views with this same width, so they cannot catch a server using another one (FreeRDP rounds the
// surface width to 32 instead). A wrong width shows as wrong colors on surfaces whose width is an
// odd number of macroblocks; check such a surface against a Windows server when changing this.
fn v2_view_width(view: &Yuv420Frame) -> usize {
    usize::from(view.width()).next_multiple_of(MACROBLOCK)
}

/// Writes each of `samples` to two columns of `out`, and the last one to a single column when `out` has an odd one left.
fn double_samples(out: &mut [u8], samples: &[u8]) {
    let whole_pairs = out.len() / 2;
    for (pair, &sample) in out.chunks_exact_mut(2).zip(samples) {
        pair[0] = sample;
        pair[1] = sample;
    }
    if let (Some(last), Some(&sample)) = (out.get_mut(2 * whole_pairs), samples.get(whole_pairs)) {
        *last = sample;
    }
}

/// Writes `samples` to the odd columns of `out`, whose first column is an even one.
fn fill_odd_samples(out: &mut [u8], samples: &[u8]) {
    for (pair, &sample) in out.chunks_exact_mut(2).zip(samples) {
        pair[1] = sample;
    }
}

/// Writes the even columns of `out`, whose first column is the even column `left` of the picture.
///
/// Columns that are multiples of four come from the first row of samples, and the others from the second.
/// Both rows start at the picture's first column.
fn fill_even_samples(out: &mut [u8], left: usize, [first, second]: [&[u8]; 2]) {
    // The row can start with the second pair of a group of four columns.
    let started = left % 4 / 2;
    let (pair, out) = out.split_at_mut((2 * started).min(out.len()));
    if let ([sample, ..], Some(&second)) = (pair, second.get(left / 4)) {
        *sample = second;
    }
    let group = left / 4 + started;
    let first = first.get(group..).unwrap_or_default();
    let second = second.get(group..).unwrap_or_default();
    let whole_groups = out.len() / 4;
    for ((group, &first), &second) in out.chunks_exact_mut(4).zip(first).zip(second) {
        group[0] = first;
        group[2] = second;
    }
    // A last pair is left when the row ends at a column that is no multiple of four.
    if let (Some(last), Some(&first)) = (out.get_mut(4 * whole_groups), first.get(whole_groups)) {
        *last = first;
    }
}

/// Recovers the even-column chroma samples of an even row from the main view's 2x2 averages and
/// each block's other three samples ([MS-RDPEGFX] 3.3.8.3.2), and copies the odd-column ones.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn reverse_filter_row(row: &[u8], below: &[u8], out: &mut [u8]) {
    let blocks = row.chunks_exact(2).zip(below.chunks_exact(2));
    for (out, (row, below)) in out.chunks_exact_mut(2).zip(blocks) {
        out[0] = reverse_filter(row[0], row[1], below[0], below[1]);
        out[1] = row[1];
    }
}

/// A change below the threshold is quantization noise, so the average is kept.
fn reverse_filter(average: u8, right: u8, below: u8, diagonal: u8) -> u8 {
    let average = i16::from(average);
    let reversed = (4 * average - i16::from(right) - i16::from(below) - i16::from(diagonal)).clamp(0, 255);
    let kept = (reversed - average).abs() < REVERSE_FILTER_THRESHOLD;
    let [low, _] = if kept { average } else { reversed }.to_le_bytes();
    low
}

fn average(a: u8, b: u8, c: u8, d: u8) -> u8 {
    clamp_channel((i32::from(a) + i32::from(b) + i32::from(c) + i32::from(d) + 2) >> 2)
}

/// Converts a pixel with the reverse transform of [MS-RDPEGFX] 3.3.8.3.1 ("Color Conversion").
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
pub(crate) fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let luma = 256 * i32::from(y);
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_channel((luma + 403 * v) >> 8),
        clamp_channel((luma - 48 * u - 120 * v) >> 8),
        clamp_channel((luma + 475 * u) >> 8),
        0xFF,
    ]
}

/// Converts a row of a YUV 4:2:0 picture like [`yuv_to_rgba`], where each chroma sample serves two pixels.
///
/// `starts_odd` is set when the first pixel is the second one of its chroma sample.
///
/// Luma has the factor 256 in the transform, so dividing by it leaves an exact sum of luma and a chroma term.
/// Steps of a fixed size let the compiler use vector instructions for the rest.
pub(crate) fn yuv420_row_to_rgba(y: &[u8], starts_odd: bool, u: &[u8], v: &[u8], rgba: &mut [u8]) {
    const PAIRS: usize = STEP / 2;

    let odd = usize::from(starts_odd && !y.is_empty());
    let (first_y, y) = y.split_at(odd);
    let (first_rgba, rgba) = rgba.split_at_mut(odd * 4);
    if let ([y], [u, ..], [v, ..]) = (first_y, u, v) {
        first_rgba.copy_from_slice(&yuv_to_rgba(*y, *u, *v));
    }
    let (u, v) = (u.get(odd..).unwrap_or_default(), v.get(odd..).unwrap_or_default());

    // INVARIANT: the chroma rows cover the luma row, so each full step has its chroma samples.
    let steps = y
        .chunks_exact(2 * PAIRS)
        .zip(u.chunks_exact(PAIRS).zip(v.chunks_exact(PAIRS)))
        .zip(rgba.chunks_exact_mut(8 * PAIRS));
    for ((y, (u, v)), out) in steps {
        let (mut red, mut green, mut blue) = ([0; 2 * PAIRS], [0; 2 * PAIRS], [0; 2 * PAIRS]);
        for pair in 0..PAIRS {
            let terms = chroma_terms(u[pair], v[pair]);
            [red[2 * pair], green[2 * pair], blue[2 * pair]] = terms;
            [red[2 * pair + 1], green[2 * pair + 1], blue[2 * pair + 1]] = terms;
        }
        write_pixels(y, &red, &green, &blue, out);
    }
    let done = y.len() - y.len() % (2 * PAIRS);
    let pixels = y.iter().zip(rgba.chunks_exact_mut(4)).enumerate().skip(done);
    for (column, (&y, out)) in pixels {
        let (Some(&u), Some(&v)) = (u.get(column / 2), v.get(column / 2)) else {
            break;
        };
        out.copy_from_slice(&yuv_to_rgba(y, u, v));
    }
}

/// Converts a row of a YUV 4:4:4 picture like [`yuv_to_rgba`], in the steps of [`yuv420_row_to_rgba`].
fn yuv444_row_to_rgba(y: &[u8], u: &[u8], v: &[u8], rgba: &mut [u8]) {
    let steps = y
        .chunks_exact(STEP)
        .zip(u.chunks_exact(STEP).zip(v.chunks_exact(STEP)))
        .zip(rgba.chunks_exact_mut(4 * STEP));
    for ((y, (u, v)), out) in steps {
        let (mut red, mut green, mut blue) = ([0; STEP], [0; STEP], [0; STEP]);
        for index in 0..STEP {
            [red[index], green[index], blue[index]] = chroma_terms(u[index], v[index]);
        }
        write_pixels(y, &red, &green, &blue, out);
    }
    let done = y.len() - y.len() % STEP;
    let rest = y[done..].iter().zip(u[done..].iter().zip(&v[done..]));
    for ((&y, (&u, &v)), out) in rest.zip(rgba[4 * done..].chunks_exact_mut(4)) {
        out.copy_from_slice(&yuv_to_rgba(y, u, v));
    }
}

/// What the chroma samples of a pixel add to its luma, for red, green and blue.
///
/// The factors 403 and 475 of the transform are split into 256 + 147 and 256 + 219.
/// The part 256 divides out exactly, and what is left fits 16 bits, for which every x86-64 processor has vector
/// multiplications.
fn chroma_terms(u: u8, v: u8) -> [i16; 3] {
    let (u, v) = (i16::from(u) - 128, i16::from(v) - 128);
    [v + ((147 * v) >> 8), (-48 * u - 120 * v) >> 8, u + ((219 * u) >> 8)]
}

/// Writes [`STEP`] pixels from their luma and chroma terms.
fn write_pixels(y: &[u8], red: &[i16; STEP], green: &[i16; STEP], blue: &[i16; STEP], out: &mut [u8]) {
    // The channels are paired up first, so that values stay as narrow as possible.
    let (mut red_green, mut blue_alpha) = ([0; STEP], [0; STEP]);
    for index in 0..STEP {
        let y = i16::from(y[index]);
        let channel = |term: i16| (y + term).clamp(0, 255).cast_unsigned();
        red_green[index] = channel(red[index]) | (channel(green[index]) << 8);
        blue_alpha[index] = channel(blue[index]) | 0xFF00;
    }
    for (out, (red_green, blue_alpha)) in out.chunks_exact_mut(4).zip(red_green.into_iter().zip(blue_alpha)) {
        let pixel = u32::from(red_green) | (u32::from(blue_alpha) << 16);
        out.copy_from_slice(&pixel.to_le_bytes());
    }
}

/// Converts a pixel with the forward transform of [MS-RDPEGFX] 3.3.8.3.1 ("Color Conversion").
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn rgb_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    (
        clamp_channel((54 * r + 183 * g + 18 * b) >> 8),
        clamp_channel(((-29 * r - 99 * g + 128 * b) >> 8) + 128),
        clamp_channel(((128 * r - 116 * g - 12 * b) >> 8) + 128),
    )
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}
