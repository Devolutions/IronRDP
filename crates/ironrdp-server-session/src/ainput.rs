use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::{PduResult, decode_err};

use crate::MouseEvent;

/// Server end of the FreeRDP Advanced Input channel (`FreeRDP::Advanced::Input`, [`ironrdp_ainput`]).
///
/// Attach it to the DRDYNVC server; the stage reads what it received after each DRDYNVC PDU.
pub struct AInputHandler {
    /// Whether the client has sent mouse input over this channel. Advanced Input then owns
    /// mouse delivery, and mouse events from the overlapping core input path are dropped.
    owns_mouse: bool,
    /// Mouse events received since the stage last took them.
    mouse_events: Vec<MouseEvent>,
    /// Whether the client opened the channel since the stage last checked.
    opened: bool,
}

impl AInputHandler {
    pub fn new() -> Self {
        Self {
            owns_mouse: false,
            mouse_events: Vec::new(),
            opened: false,
        }
    }

    pub(crate) fn owns_mouse(&self) -> bool {
        self.owns_mouse
    }

    pub(crate) fn take_mouse_events(&mut self) -> Vec<MouseEvent> {
        core::mem::take(&mut self.mouse_events)
    }

    pub(crate) fn take_opened(&mut self) -> bool {
        core::mem::take(&mut self.opened)
    }
}

impl Default for AInputHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl_as_any!(AInputHandler);

/// The largest message reassembled from a client: a mouse event, its only message, is 26 bytes.
const MAX_MESSAGE_SIZE: usize = 4 * 1024;

impl DvcProcessor for AInputHandler {
    fn channel_name(&self) -> &str {
        ironrdp_ainput::CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        use ironrdp_ainput::{ServerPdu, VersionPdu};

        self.opened = true;

        let pdu = ServerPdu::Version(VersionPdu::default());

        Ok(vec![Box::new(pdu)])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        use ironrdp_ainput::ClientPdu;

        match decode(payload).map_err(|e| decode_err!(e))? {
            ClientPdu::Mouse(pdu) => {
                self.owns_mouse = true;
                self.mouse_events.push(pdu.into());
            }
        }

        Ok(Vec::new())
    }
}

impl DvcServerProcessor for AInputHandler {}
