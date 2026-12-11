//! The monitor layout asked for before the Display Control channel is ready.
//!
//! [MS-RDPEDISP] 2.2.2.1 has the client fit a monitor layout to the server's capabilities, which arrive on the channel
//! a moment after the session becomes active.
//! A layout asked for earlier is held and sent when they arrive, instead of being dropped.
//!
//! [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/8989a211-984e-4ecc-80f3-60694fc4b476

use std::sync::{Arc, Mutex, PoisonError};

use ironrdp::displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlMonitorLayout, DisplayControlPdu};
use ironrdp::dvc::DvcMessage;
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

/// A single primary monitor, as `resize` asks for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LayoutRequest {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale_factor: Option<u32>,
    pub(crate) physical_size: Option<(u32, u32)>,
}

/// The last layout asked for while Display Control was not ready.
///
/// The session holds it, and the Display Control channel sends it when the server's capabilities arrive.
#[derive(Clone, Default)]
pub(crate) struct HeldLayout(Arc<Mutex<Option<LayoutRequest>>>);

impl HeldLayout {
    /// Holds `request` in place of any layout held before it.
    pub(crate) fn hold(&self, request: LayoutRequest) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(request);
    }

    /// The callback a `DisplayControlClient` runs when the server's capabilities arrive, which sends the held layout.
    pub(crate) fn on_capabilities(
        &self,
    ) -> impl Fn(DisplayControlCapabilities) -> PduResult<Vec<DvcMessage>> + Send + 'static {
        let held = self.clone();
        move |capabilities| Ok(held.messages_for(&capabilities))
    }

    /// The held layout fitted to the server's `capabilities`, as the messages that send it.
    ///
    /// Returns none when no layout is held, or when the held one cannot be sent, which leaves the session at its
    /// current layout rather than ending it.
    fn messages_for(&self, capabilities: &DisplayControlCapabilities) -> Vec<DvcMessage> {
        let Some(request) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return Vec::new();
        };
        let layout = DisplayControlMonitorLayout::new_single_primary_monitor(
            request.width,
            request.height,
            request.scale_factor,
            request.physical_size,
        )
        .and_then(|layout| layout.fit_to_capabilities(capabilities));
        match layout {
            Ok(layout) => {
                debug!(?request, "Sending the monitor layout held for Display Control");
                vec![Box::new(DisplayControlPdu::from(layout))]
            }
            Err(error) => {
                warn!(?request, %error, "The monitor layout held for Display Control cannot be sent");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ironrdp::displaycontrol::client::DisplayControlClient;
    use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;
    use ironrdp::dvc::DvcProcessor as _;

    use super::*;

    const CHANNEL_ID: u32 = 7;

    fn request(width: u32, height: u32, scale_factor: Option<u32>) -> LayoutRequest {
        LayoutRequest {
            width,
            height,
            scale_factor,
            physical_size: None,
        }
    }

    /// The monitors a Display Control client sends when `capabilities` arrive, decoded as the server reads them.
    fn sent_on(held: &HeldLayout, capabilities: DisplayControlCapabilities) -> Vec<MonitorLayoutEntry> {
        let mut client = DisplayControlClient::new(held.on_capabilities());
        let caps = ironrdp_core::encode_vec(&DisplayControlPdu::Caps(capabilities)).unwrap();
        client
            .process(CHANNEL_ID, &caps)
            .unwrap()
            .iter()
            .flat_map(|message| {
                let bytes = ironrdp_core::encode_vec(message.as_ref()).unwrap();
                match ironrdp_core::decode::<DisplayControlPdu>(&bytes).unwrap() {
                    DisplayControlPdu::MonitorLayout(layout) => layout.monitors().to_vec(),
                    DisplayControlPdu::Caps(_) => panic!("a client sends no capabilities"),
                }
            })
            .collect()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_layout_held_before_the_capabilities_is_sent_when_they_arrive() {
        // oracle: spec MS-RDPEDISP §2.2.2.1 - the client adheres to the capabilities when sending a layout,
        // so a layout asked for before them is sent once they arrive.
        let held = HeldLayout::default();
        held.hold(request(1920, 1080, Some(150)));

        let monitors = sent_on(&held, DisplayControlCapabilities::single_monitor());

        assert_eq!(monitors.len(), 1);
        assert!(monitors[0].is_primary());
        assert_eq!(monitors[0].dimensions(), (1920, 1080));
        assert_eq!(monitors[0].desktop_scale_factor(), Some(150));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn only_the_last_layout_held_is_sent_and_only_once() {
        // oracle: reference crates/ironrdp-client/src/rdp.rs - the native client's resize queue keeps only the
        // latest request while Display Control is not ready.
        let held = HeldLayout::default();
        held.hold(request(1280, 720, Some(100)));
        held.hold(request(1600, 900, Some(125)));

        let monitors = sent_on(&held, DisplayControlCapabilities::single_monitor());

        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].dimensions(), (1600, 900));
        assert_eq!(monitors[0].desktop_scale_factor(), Some(125));
        // oracle: mutant sending a held layout again when the server reopens the channel.
        assert!(sent_on(&held, DisplayControlCapabilities::single_monitor()).is_empty());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn nothing_is_sent_when_no_layout_is_held() {
        // oracle: mutant sending a layout nobody asked for.
        assert!(sent_on(&HeldLayout::default(), DisplayControlCapabilities::single_monitor()).is_empty());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_held_layout_is_fitted_to_the_servers_capabilities() {
        // oracle: spec MS-RDPEDISP §3.2.5.2 - the layout's area MUST NOT exceed
        // MaxNumMonitors * MaxMonitorAreaFactorA * MaxMonitorAreaFactorB.
        let held = HeldLayout::default();
        held.hold(request(3840, 2160, Some(100)));

        let monitors = sent_on(&held, DisplayControlCapabilities::new(1, 1920, 1080).unwrap());

        let (width, height) = monitors[0].dimensions();
        assert!(u64::from(width) * u64::from(height) <= 1920 * 1080);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_held_layout_display_control_cannot_take_is_dropped() {
        // oracle: spec MS-RDPEDISP §2.2.2.2.1 - a monitor's height is at least 200 pixels.
        // oracle: mutant failing the channel, and with it the session, over a layout that cannot be sent.
        let held = HeldLayout::default();
        held.hold(request(1920, 100, Some(100)));

        assert!(sent_on(&held, DisplayControlCapabilities::single_monitor()).is_empty());
    }
}
