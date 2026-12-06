use alloc::vec::Vec;

use ironrdp_core::decode;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use tracing::warn;

use crate::{MouseEvent, ServerActiveStageOutput, ServerSessionError, ServerSessionErrorExt as _, ServerSessionResult};

/// Decodes a Client Fast-Path Input Event PDU ([MS-RDPBCGR] 2.2.8.1.2) into input outputs.
///
/// Mouse events are dropped unless `core_mouse` is set, that is, unless the core input path
/// owns mouse delivery.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub(crate) fn process(frame: &[u8], core_mouse: bool) -> ServerSessionResult<Vec<ServerActiveStageOutput>> {
    let input: FastPathInput = decode(frame).map_err(ServerSessionError::decode)?;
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
                warn!(quality, "Received QoE");
                None
            }
        })
        .collect())
}
