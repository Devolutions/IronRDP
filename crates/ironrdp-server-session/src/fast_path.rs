use alloc::vec;
use alloc::vec::Vec;
use core::{cmp, fmt};

use ironrdp_core::{Encode as _, WriteCursor, decode};
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::rdp::capability_sets::{Rail, RailSupportLevel, WindowList, WindowSupportLevel};
use ironrdp_pdu::window::{WindowOrderBody, WindowingOrder};
use tracing::trace;

use crate::{MouseEvent, ServerActiveStageOutput, ServerSessionError, ServerSessionErrorExt as _, ServerSessionResult};

/// The maximum amount of data, not including headers, in a single TS_FP_UPDATE_PDU.
pub const MAX_FASTPATH_UPDATE_SIZE: usize = 16_374;

const FASTPATH_HEADER_SIZE: usize = 6;

/// The RemoteApp capabilities both peers advertised.
pub(crate) struct RemoteApp {
    pub(crate) rail: Rail,
    pub(crate) window_list: WindowList,
}

/// Fast-path update encoding state negotiated for the connection.
pub(crate) struct Processor {
    /// RemoteApp capabilities, present when RemoteApp was negotiated.
    remote_app: Option<RemoteApp>,
    /// The client's Multifragment Update MaxRequestSize ([MS-RDPBCGR] 2.2.7.2.6).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    max_graphics_size: Option<usize>,
}

/// Decodes a Client Fast-Path Input Event PDU ([MS-RDPBCGR] 2.2.8.1.2) into input outputs.
///
/// Mouse events are dropped unless `core_mouse` is set, that is, unless the core input path
/// owns mouse delivery.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub(crate) fn process(frame: &[u8], core_mouse: bool) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
    let input: FastPathInput<'_> = decode(frame).map_err(ServerSessionError::decode)?;
    let mouse_output = |event: MouseEvent| core_mouse.then_some(ServerActiveStageOutput::Mouse(event));
    Ok(input
        .input_events()
        .iter()
        .filter_map(|event| match *event {
            FastPathInputEvent::KeyboardEvent(flags, key) => {
                Some(ServerActiveStageOutput::Keyboard((key, flags).into()))
            }
            FastPathInputEvent::UnicodeKeyboardEvent(flags, key) => {
                Some(ServerActiveStageOutput::Keyboard((key, flags).into()))
            }
            FastPathInputEvent::SyncEvent(flags) => Some(ServerActiveStageOutput::Keyboard(flags.into())),
            FastPathInputEvent::MouseEvent(mouse) => mouse_output(mouse.into()),
            FastPathInputEvent::MouseEventEx(mouse) => mouse_output(mouse.into()),
            FastPathInputEvent::MouseEventRel(mouse) => mouse_output(mouse.into()),
            FastPathInputEvent::QoeEvent(quality) => {
                trace!(quality, "Received QoE");
                None
            }
        })
        .collect())
}

impl Processor {
    pub(crate) fn new(remote_app: Option<RemoteApp>, max_graphics_size: Option<usize>) -> Self {
        Self {
            remote_app,
            max_graphics_size,
        }
    }

    /// Applies the capabilities of a reactivation.
    pub(crate) fn reactivate(&mut self, remote_app: Option<RemoteApp>, max_graphics_size: Option<usize>) {
        self.remote_app = remote_app;
        self.max_graphics_size = max_graphics_size;
    }

    /// Encodes window orders as Fast-Path Orders updates, all fragments back to back.
    ///
    /// Fails when RemoteApp, or the support level an order requires, was not negotiated, or when
    /// the update exceeds the graphics limit.
    pub(crate) fn encode_windowing_orders(
        &self,
        server_max_request_size: u32,
        orders: &[WindowingOrder],
    ) -> ServerSessionResult<Vec<u8>> {
        let remote_app = self
            .remote_app
            .as_ref()
            .ok_or_else(|| ServerSessionError::reason("window orders", "RemoteApp was not negotiated"))?;
        if !remote_app
            .rail
            .support_level
            .contains(RailSupportLevel::SHELL_INTEGRATION_SUPPORTED)
            && orders.iter().any(|order| match order {
                WindowingOrder::Window(order) => match &order.body {
                    WindowOrderBody::Icon(icon) => icon.overlay,
                    WindowOrderBody::State(state) => state.overlay_description.is_some() || state.icon_overlay_null,
                    WindowOrderBody::Deleted => false,
                },
                _ => false,
            })
        {
            return Err(ServerSessionError::reason(
                "window orders",
                "shell integration support was not negotiated",
            ));
        }
        if remote_app.window_list.support_level != WindowSupportLevel::SupportedEx
            && orders.iter().any(WindowingOrder::requires_extended_support)
        {
            return Err(ServerSessionError::reason(
                "window orders",
                "extended Window List support was not negotiated",
            ));
        }
        let count =
            u16::try_from(orders.len()).map_err(|error| ServerSessionError::custom("window order count", error))?;
        let maximum = usize::try_from(server_max_request_size)
            .map_err(|error| ServerSessionError::custom("window update limit", error))?
            .max(MAX_FASTPATH_UPDATE_SIZE)
            .min(self.max_graphics_size.unwrap_or(0).max(MAX_FASTPATH_UPDATE_SIZE));
        let length = orders
            .iter()
            .try_fold(2 /* numberOrders */, |length: usize, order| {
                length.checked_add(order.size()).filter(|length| *length <= maximum)
            })
            .ok_or_else(|| ServerSessionError::reason("window orders", "update exceeds the graphics limit"))?;
        // INVARIANT: The buffer holds numberOrders plus each order's encoded size.
        let mut data = vec![0; length];
        let mut cursor = WriteCursor::new(&mut data);
        cursor.write_u16(count);
        for order in orders {
            order.encode(&mut cursor).map_err(ServerSessionError::encode)?;
        }

        let mut update = Vec::with_capacity(data.len());
        let mut fragments = UpdateFragmenter::new(UpdateCode::Orders, data);
        let mut buffer = vec![0; fragments.size_hint()];
        while let Some(written) = fragments.next(&mut buffer) {
            update.extend_from_slice(&buffer[..written]);
        }
        Ok(update)
    }
}

/// Splits the data of one server update into Fast-Path Update PDUs ([MS-RDPBCGR] 2.2.9.1.2.1) of at most
/// [`MAX_FASTPATH_UPDATE_SIZE`] bytes of data each.
///
/// It reads no connection state.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub struct UpdateFragmenter {
    code: UpdateCode,
    index: usize,
    data: Vec<u8>,
    position: usize,
}

impl fmt::Debug for UpdateFragmenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateFragmenter")
            .field("len", &self.data.len())
            .finish()
    }
}

impl UpdateFragmenter {
    pub fn new(code: UpdateCode, data: Vec<u8>) -> Self {
        Self {
            code,
            index: 0,
            data,
            position: 0,
        }
    }

    /// The size of the update data, without the headers of its fragments.
    pub fn data_len(&self) -> usize {
        self.data.len()
    }

    /// The size of a buffer large enough for any fragment.
    pub fn size_hint(&self) -> usize {
        FASTPATH_HEADER_SIZE + cmp::min(self.data.len(), MAX_FASTPATH_UPDATE_SIZE)
    }

    /// Encodes the next fragment into `dst` and returns its size, or `None` once all are encoded.
    pub fn next(&mut self, dst: &mut [u8]) -> Option<usize> {
        let (consumed, written) = self.encode_next(dst)?;
        self.position += consumed;
        self.index = self.index.checked_add(1)?;
        Some(written)
    }

    fn encode_next(&mut self, dst: &mut [u8]) -> Option<(usize, usize)> {
        match self.data.len() - self.position {
            0 if self.index == 0 => self
                .encode_fastpath(Fragmentation::Single, &[], dst)
                .map(|written| (0, written)),
            0 => None,

            1..=MAX_FASTPATH_UPDATE_SIZE => {
                let frag = if self.index > 0 {
                    Fragmentation::Last
                } else {
                    Fragmentation::Single
                };

                self.encode_fastpath(frag, &self.data[self.position..], dst)
                    .map(|written| (self.data.len() - self.position, written))
            }

            _ => {
                let frag = if self.index > 0 {
                    Fragmentation::Next
                } else {
                    Fragmentation::First
                };

                self.encode_fastpath(
                    frag,
                    &self.data[self.position..MAX_FASTPATH_UPDATE_SIZE + self.position],
                    dst,
                )
                .map(|written| (MAX_FASTPATH_UPDATE_SIZE, written))
            }
        }
    }

    fn encode_fastpath(&self, frag: Fragmentation, data: &[u8], dst: &mut [u8]) -> Option<usize> {
        let mut cursor = WriteCursor::new(dst);

        let update = FastPathUpdatePdu {
            fragmentation: frag,
            update_code: self.code,
            compression_flags: None,
            compression_type: None,
            data,
        };

        let header = FastPathHeader::new(EncryptionFlags::empty(), update.size());

        header.encode(&mut cursor).ok()?;
        update.encode(&mut cursor).ok()?;

        Some(cursor.pos())
    }
}
