//! Client side of the RemoteApp graphics redirection channel.
//!
//! The server draws each RemoteApp window into a buffer inside a shared memory pool and announces
//! it with Present Buffer. The client copies the changed part out of shared memory, hands it to its
//! window presentation, and acknowledges the present so the server may draw into the buffer again.
//! Opening pools and presenting windows are left to a [`GfxRedirBackend`], so this crate performs no
//! I/O.
//!
//! Only unrotated presents are shown, which are all WSLg's compositor sends. A present that asks
//! for a rotation is acknowledged without being shown.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{Decode as _, ReadCursor, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::{PduResult, decode_err, pdu_other_err};
use tracing::{debug, warn};

use crate::pdu::{
    CAPS_VERSION_2_0, CapabilitySet, CreateBufferPdu, GfxRedirPdu, PIXEL_FORMAT_ARGB_8888, PIXEL_FORMAT_XRGB_8888,
    PresentBufferPdu,
};

/// Largest edge of a scaled presentation, as for graphics pipeline output.
const MAX_TARGET_DIM: u32 = 32766;

/// Largest scaled presentation, in bytes, so that a server cannot make the client allocate more
/// than its pool holds by asking for a huge target.
const MAX_PRESENT_BYTES: usize = 256 * 1024 * 1024;

/// A shared memory section the server opened as a pool.
pub trait SharedMemoryPool: Send {
    /// Size of the mapped section in bytes.
    fn len(&self) -> usize;

    /// Whether the mapped section is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies `dst.len()` bytes starting at `offset` into `dst`.
    ///
    /// Returns `false`, leaving `dst` unspecified, when the range is outside the section.
    fn read(&self, offset: usize, dst: &mut [u8]) -> bool;
}

/// The platform half of the channel: opening pools and presenting window content.
pub trait GfxRedirBackend: Send {
    /// Maps the shared memory section named `section_name` of at least `size` bytes.
    ///
    /// Returns `None` when it cannot be opened; presents from that pool are then acknowledged
    /// without being shown.
    fn open_pool(&mut self, section_name: &str, size: u64) -> Option<Box<dyn SharedMemoryPool>>;

    /// Shows changed window content.
    ///
    /// Returns `false` when the presentation was dropped; the window's next presentation then
    /// carries its whole content.
    fn present(&mut self, presentation: WindowPresentation) -> bool;
}

/// Changed content of a RemoteApp window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPresentation {
    pub window_id: u64,
    /// Size of the window content, which `region` lies in.
    pub width: u32,
    pub height: u32,
    /// Changed region: left and top inclusive, right and bottom exclusive.
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    /// Straight-alpha RGBA8888 pixels of the region, row-major.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct Buffer {
    pool_id: u64,
    offset: usize,
    stride: usize,
    width: u32,
    height: u32,
    has_alpha: bool,
}

/// Client for the `Microsoft::Windows::RDS::RemoteAppGraphicsRedirection` dynamic channel.
pub struct GfxRedirClient {
    backend: Box<dyn GfxRedirBackend>,
    pools: BTreeMap<u64, Box<dyn SharedMemoryPool>>,
    buffers: BTreeMap<u64, Buffer>,
    /// Windows whose last presentation was dropped, so their next one must be complete.
    stale_windows: BTreeSet<u64>,
}

impl GfxRedirClient {
    pub fn new(backend: Box<dyn GfxRedirBackend>) -> Self {
        Self {
            backend,
            pools: BTreeMap::new(),
            buffers: BTreeMap::new(),
            stale_windows: BTreeSet::new(),
        }
    }

    fn create_buffer(&mut self, create: &CreateBufferPdu) {
        let has_alpha = match create.format {
            PIXEL_FORMAT_ARGB_8888 => true,
            PIXEL_FORMAT_XRGB_8888 => false,
            format => {
                warn!(
                    buffer_id = create.buffer_id,
                    format, "Ignoring a buffer with an unknown pixel format"
                );
                return;
            }
        };
        let fits = || -> Option<()> {
            let pool = self.pools.get(&create.pool_id)?;
            let offset = usize::try_from(create.offset).ok()?;
            let stride = usize::try_from(create.stride).ok()?;
            let row_bytes = usize::try_from(create.width).ok()?.checked_mul(4)?;
            let height = usize::try_from(create.height).ok()?;
            let end = stride.checked_mul(height)?.checked_add(offset)?;
            (row_bytes != 0 && height != 0 && row_bytes <= stride && end <= pool.len()).then_some(())
        };
        if fits().is_none() {
            warn!(
                buffer_id = create.buffer_id,
                pool_id = create.pool_id,
                "Ignoring an empty buffer or one that does not fit its pool"
            );
            return;
        }
        self.buffers.insert(
            create.buffer_id,
            Buffer {
                pool_id: create.pool_id,
                offset: usize::try_from(create.offset).expect("checked above"),
                stride: usize::try_from(create.stride).expect("checked above"),
                width: create.width,
                height: create.height,
                has_alpha,
            },
        );
    }

    fn present(&mut self, present: &PresentBufferPdu) {
        if present.orientation != 0 {
            warn!(
                window_id = present.window_id,
                orientation = present.orientation,
                "Ignoring a rotated present"
            );
            return;
        }
        let Some(buffer) = self.buffers.get(&present.buffer_id).copied() else {
            debug!(buffer_id = present.buffer_id, "Present for an unknown buffer");
            return;
        };
        let Some(pool) = self.pools.get(&buffer.pool_id) else {
            debug!(pool_id = buffer.pool_id, "Present from a pool that is not open");
            return;
        };

        let scaled = (present.target_width, present.target_height) != (buffer.width, buffer.height)
            && present.target_width != 0
            && present.target_height != 0;
        let presentation = if scaled {
            read_scaled(pool.as_ref(), &buffer, present)
        } else {
            let (left, top, right, bottom) = if self.stale_windows.contains(&present.window_id) {
                (0, 0, buffer.width, buffer.height)
            } else {
                clip(&present.dirty_rect, buffer.width, buffer.height)
            };
            read_region(pool.as_ref(), &buffer, present.window_id, (left, top, right, bottom))
        };
        let Some(presentation) = presentation else {
            warn!(buffer_id = present.buffer_id, "Could not read a presented buffer");
            return;
        };
        if presentation.left == presentation.right || presentation.top == presentation.bottom {
            return;
        }
        if self.backend.present(presentation) {
            self.stale_windows.remove(&present.window_id);
        } else {
            self.stale_windows.insert(present.window_id);
        }
    }
}

/// The dirty rectangle clipped to the buffer, as left, top, right and bottom.
fn clip(rect: &crate::pdu::Rect32, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let left = rect.left.min(width);
    let top = rect.top.min(height);
    let right = rect.left.saturating_add(rect.width).min(width);
    let bottom = rect.top.saturating_add(rect.height).min(height);
    (left, top, right.max(left), bottom.max(top))
}

/// Converts one pixel to straight-alpha RGBA.
///
/// Both pixel formats are little-endian 32-bit `0xAARRGGBB` words, so the bytes are B, G, R, A.
/// ARGB colors are premultiplied by alpha, as WSLg's compositor copies them with pixman, so they
/// are divided by it, rounding to the nearest value.
fn to_rgba(pixel: &[u8], has_alpha: bool) -> [u8; 4] {
    if !has_alpha {
        return [pixel[2], pixel[1], pixel[0], 0xFF];
    }
    let alpha = pixel[3];
    let unpremultiply = |color: u8| -> u8 {
        if alpha == 0 {
            return 0;
        }
        let straight = (u16::from(color) * 255 + u16::from(alpha) / 2) / u16::from(alpha);
        u8::try_from(straight).unwrap_or(u8::MAX)
    };
    [
        unpremultiply(pixel[2]),
        unpremultiply(pixel[1]),
        unpremultiply(pixel[0]),
        alpha,
    ]
}

fn read_row(pool: &dyn SharedMemoryPool, buffer: &Buffer, row: u32, row_bytes: &mut [u8]) -> Option<()> {
    let offset = buffer
        .offset
        .checked_add(usize::try_from(row).ok()?.checked_mul(buffer.stride)?)?;
    pool.read(offset, row_bytes).then_some(())
}

fn read_region(
    pool: &dyn SharedMemoryPool,
    buffer: &Buffer,
    window_id: u64,
    (left, top, right, bottom): (u32, u32, u32, u32),
) -> Option<WindowPresentation> {
    let width = usize::try_from(right - left).ok()?;
    let mut row = vec![0u8; usize::try_from(buffer.width).ok()? * 4];
    let mut rgba = Vec::with_capacity(width * usize::try_from(bottom - top).ok()? * 4);
    for y in top..bottom {
        read_row(pool, buffer, y, &mut row)?;
        let start = usize::try_from(left).ok()? * 4;
        for pixel in row[start..start + width * 4].chunks_exact(4) {
            rgba.extend_from_slice(&to_rgba(pixel, buffer.has_alpha));
        }
    }
    Some(WindowPresentation {
        window_id,
        width: buffer.width,
        height: buffer.height,
        left,
        top,
        right,
        bottom,
        rgba,
    })
}

/// The whole buffer resampled to the target size with nearest-neighbour sampling.
fn read_scaled(pool: &dyn SharedMemoryPool, buffer: &Buffer, present: &PresentBufferPdu) -> Option<WindowPresentation> {
    let (target_width, target_height) = (present.target_width, present.target_height);
    if target_width > MAX_TARGET_DIM || target_height > MAX_TARGET_DIM {
        return None;
    }
    let byte_len = usize::try_from(target_width)
        .ok()?
        .checked_mul(usize::try_from(target_height).ok()?)?
        .checked_mul(4)?;
    if byte_len > MAX_PRESENT_BYTES {
        return None;
    }
    let source_width = u64::from(buffer.width);
    let source_height = u64::from(buffer.height);
    let mut row = vec![0u8; usize::try_from(buffer.width).ok()? * 4];
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(byte_len).ok()?;
    let mut loaded_row = None;
    for y in 0..target_height {
        let source_y = u32::try_from(u64::from(y) * source_height / u64::from(target_height)).ok()?;
        if loaded_row != Some(source_y) {
            read_row(pool, buffer, source_y, &mut row)?;
            loaded_row = Some(source_y);
        }
        for x in 0..target_width {
            let source_x = usize::try_from(u64::from(x) * source_width / u64::from(target_width)).ok()?;
            rgba.extend_from_slice(&to_rgba(&row[source_x * 4..source_x * 4 + 4], buffer.has_alpha));
        }
    }
    Some(WindowPresentation {
        window_id: present.window_id,
        width: target_width,
        height: target_height,
        left: 0,
        top: 0,
        right: target_width,
        bottom: target_height,
        rgba,
    })
}

impl_as_any!(GfxRedirClient);

impl DvcProcessor for GfxRedirClient {
    fn channel_name(&self) -> &str {
        crate::CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        // The largest server PDU is Open Pool with a maximal section name.
        Some(4096)
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(vec![Box::new(GfxRedirPdu::CapsAdvertise(vec![
            CapabilitySet::version_2_0(),
        ]))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu = GfxRedirPdu::decode(&mut ReadCursor::new(payload)).map_err(|e| decode_err!(e))?;
        match pdu {
            GfxRedirPdu::CapsConfirm(set) => {
                if set.version != CAPS_VERSION_2_0 {
                    return Err(pdu_other_err!(
                        "GfxRedirClient",
                        "server confirmed an unadvertised version"
                    ));
                }
                debug!("Graphics redirection capabilities confirmed");
            }
            GfxRedirPdu::OpenPool(pool) => match self.backend.open_pool(&pool.section_name, pool.pool_size) {
                Some(mapped) => {
                    self.pools.insert(pool.pool_id, mapped);
                }
                None => {
                    warn!(pool_id = pool.pool_id, section = %pool.section_name, "Could not open a shared memory pool")
                }
            },
            GfxRedirPdu::ClosePool { pool_id } => {
                self.pools.remove(&pool_id);
                self.buffers.retain(|_, buffer| buffer.pool_id != pool_id);
            }
            GfxRedirPdu::CreateBuffer(create) => self.create_buffer(&create),
            GfxRedirPdu::DestroyBuffer { buffer_id } => {
                self.buffers.remove(&buffer_id);
            }
            GfxRedirPdu::PresentBuffer(present) => {
                self.present(&present);
                // The server waits for every acknowledgement before it reuses or destroys a buffer.
                return Ok(vec![Box::new(GfxRedirPdu::PresentBufferAck {
                    window_id: present.window_id,
                    present_id: present.present_id,
                })]);
            }
            GfxRedirPdu::Error { error_code } => warn!(error_code, "Graphics redirection error from the server"),
            GfxRedirPdu::LegacyCaps { .. } | GfxRedirPdu::CapsAdvertise(_) | GfxRedirPdu::PresentBufferAck { .. } => {
                return Err(pdu_other_err!("GfxRedirClient", "unexpected client-to-server PDU"));
            }
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.buffers.clear();
        self.pools.clear();
        self.stale_windows.clear();
    }
}

impl DvcClientProcessor for GfxRedirClient {}
