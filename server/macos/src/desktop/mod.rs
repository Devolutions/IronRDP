//! Main-display sharing, separate from RemoteApp publication.

use core::num::{NonZeroU16, NonZeroUsize};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, ensure};
use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, ConnectionInfo, DesktopSize, DisplayContext, DisplayUpdate, KeyboardEvent,
    MouseEvent, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerError,
    ServerErrorExt as _, ServerResult,
};
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
use tokio::time::{Interval, MissedTickBehavior};
use tracing::warn;

use crate::config::DesktopOptions;
use crate::controller::InputState;
use crate::native::{self, Capture, Permissions};

impl ConnectionHandler for Desktop {
    fn on_accept(&mut self, _peer: core::net::SocketAddr) -> bool {
        // Refresh before Demand Active even if the display changed while no client was connected.
        match self.geometry() {
            Ok(geometry) => {
                self.session.lock().expect("desktop lock poisoned").geometry = geometry;
                true
            }
            Err(error) => {
                warn!(%error, "Refusing connection while desktop is unavailable");
                false
            }
        }
    }

    fn on_client_info(&mut self, flags: ClientInfoFlags) -> ServerResult<()> {
        if flags.contains(ClientInfoFlags::RAIL) {
            return Err(ServerError::reason("client info", "desktop session required"));
        }
        Ok(())
    }

    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        self.session.lock().expect("desktop lock poisoned").can_resize = info
            .client_bitmap_capabilities
            .as_ref()
            .is_some_and(|b| b.desktop_resize_flag);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    points: DesktopSize,
    frame: DesktopSize,
}

impl Geometry {
    fn read(id: u32, native_pixels: bool) -> anyhow::Result<Self> {
        ensure!(id == CGMainDisplayID(), "main display changed");
        let (width, height) = native::main_display_size();
        let points = DesktopSize { width, height };
        let frame = if native_pixels {
            let mode = CGDisplayCopyDisplayMode(id).context("main display mode unavailable")?;
            DesktopSize {
                width: u16::try_from(CGDisplayMode::pixel_width(Some(&mode)))?,
                height: u16::try_from(CGDisplayMode::pixel_height(Some(&mode)))?,
            }
        } else {
            points
        };
        ensure!(
            (1..=8192).contains(&frame.width) && (1..=8192).contains(&frame.height),
            "unsupported desktop dimensions"
        );
        Ok(Self { points, frame })
    }

    fn mouse(self, mut event: MouseEvent) -> MouseEvent {
        if let MouseEvent::Move { x, y } | MouseEvent::Button { x, y, .. } = &mut event {
            // Clamp before scaling so a drag released outside the frame stays on the shared display.
            let scale = |value: u16, pixels: u16, points: u16| {
                u16::try_from(u32::from(value.min(pixels - 1)) * u32::from(points) / u32::from(pixels))
                    .expect("scaled coordinate fits in logical bounds")
            };
            *x = scale(*x, self.frame.width, self.points.width);
            *y = scale(*y, self.frame.height, self.points.height);
        }
        event
    }
}

struct Session {
    geometry: Geometry,
    input: Option<InputState>,
    can_resize: bool,
    lost: bool,
}

#[derive(Clone)]
pub(crate) struct Desktop {
    id: u32,
    options: DesktopOptions,
    session: Arc<Mutex<Session>>,
    #[cfg(test)]
    screen: Option<Arc<loopback::Screen>>,
}

impl Desktop {
    pub(crate) fn new(options: DesktopOptions) -> anyhow::Result<Self> {
        let id = CGMainDisplayID();
        let geometry = Geometry::read(id, options.native_pixels)?;
        Ok(Self::with_geometry(id, options, geometry))
    }

    fn with_geometry(id: u32, options: DesktopOptions, geometry: Geometry) -> Self {
        Self {
            id,
            options,
            #[cfg(test)]
            screen: None,
            session: Arc::new(Mutex::new(Session {
                geometry,
                input: None,
                can_resize: false,
                lost: false,
            })),
        }
    }

    fn geometry(&self) -> anyhow::Result<Geometry> {
        #[cfg(test)]
        if let Some(screen) = &self.screen {
            return Ok(screen.geometry());
        }
        let permissions = Permissions::query();
        ensure!(
            permissions.screen_capture && permissions.control_allowed() && native::console_active(),
            "desktop permissions or console lost"
        );
        Geometry::read(self.id, self.options.native_pixels)
    }

    fn capture(&self, width: u16, height: u16) -> PendingCapture {
        #[cfg(test)]
        if let Some(screen) = &self.screen {
            let screen = Arc::clone(screen);
            return Box::pin(async move { Ok(screen.capture(width, height).await) });
        }
        Box::pin(native::capture_desktop(
            self.id,
            width,
            height,
            self.options.show_cursor,
        ))
    }

    fn dispatch(&self, translate: impl FnOnce(&mut InputState, Geometry) -> Option<native::InputEvent>) {
        let mut session = self.session.lock().expect("desktop lock poisoned");
        if session.input.is_none() {
            return;
        }
        match self.geometry() {
            Ok(geometry) if geometry == session.geometry => {
                let state = session.input.as_mut().expect("input enabled");
                if let Some(event) = translate(state, geometry) {
                    #[cfg(test)]
                    if let Some(screen) = &self.screen {
                        screen.posted.lock().unwrap().push(event);
                        return;
                    }
                    state.post(event);
                }
            }
            Ok(_) => session.input = None,
            Err(error) => {
                warn!(%error, "Disabling desktop input");
                session.input = None;
                session.lost = true;
            }
        }
    }
}

impl RdpServerInputHandler for Desktop {
    fn keyboard(&mut self, event: KeyboardEvent) {
        self.dispatch(|input, _| input.keyboard(event));
    }

    fn mouse(&mut self, event: MouseEvent) {
        self.dispatch(|input, geometry| input.mouse(geometry.mouse(event)));
        #[cfg(test)]
        if let Some(screen) = &self.screen {
            screen.received.notify_one();
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Desktop {
    async fn size(&mut self) -> DesktopSize {
        self.session.lock().expect("desktop lock poisoned").geometry.frame
    }

    async fn offers_display_control(&mut self) -> bool {
        false
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.geometry()
            .map_err(|error| ServerError::reason("desktop", error.to_string()))?;
        Ok(Box::new(Updates::new(self, ctx.display_suppressed)))
    }
}

type PendingCapture = Pin<Box<dyn Future<Output = anyhow::Result<Capture>> + Send>>;

struct Updates {
    desktop: Desktop,
    suppressed: Arc<AtomicBool>,
    interval: Interval,
    // The server cancels next_update whenever input wins the select.
    pending: Option<PendingCapture>,
    geometry: Geometry,
    hide_pointer: bool,
}

impl Updates {
    fn new(desktop: &Desktop, suppressed: Arc<AtomicBool>) -> Self {
        let mut session = desktop.session.lock().expect("desktop lock poisoned");
        session.lost = false;
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            desktop: desktop.clone(),
            suppressed,
            interval,
            pending: None,
            geometry: session.geometry,
            hide_pointer: desktop.options.show_cursor,
        }
    }

    fn check_geometry(
        &self,
        observed: anyhow::Result<Geometry>,
    ) -> core::ops::ControlFlow<Option<DisplayUpdate>, bool> {
        use core::ops::ControlFlow::{Break, Continue};

        let mut session = self.desktop.session.lock().expect("desktop lock poisoned");
        if session.lost {
            return Break(None);
        }
        let geometry = match observed {
            Ok(geometry) => geometry,
            Err(error) => {
                warn!(%error, "Desktop unavailable; disconnecting the client");
                session.input = None;
                return Break(None);
            }
        };
        if geometry == self.geometry {
            return Continue(session.input.is_some());
        }
        session.input = None;
        session.geometry = geometry;
        if !session.can_resize || geometry.frame == self.geometry.frame {
            warn!("Desktop mapping changed without a supported resize; reconnect required");
            return Break(None);
        }
        Break(Some(DisplayUpdate::Resize(geometry.frame)))
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.desktop.session.lock().expect("desktop lock poisoned").input = None;
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        use core::ops::ControlFlow::{Break, Continue};

        if core::mem::take(&mut self.hide_pointer) {
            return Ok(Some(DisplayUpdate::HidePointer));
        }
        let DesktopSize { width, height } = self.geometry.frame;
        while self.pending.is_none() {
            self.interval.tick().await;
            match self.check_geometry(self.desktop.geometry()) {
                Break(update) => return Ok(update),
                Continue(true) if self.suppressed.load(Ordering::Acquire) => continue,
                Continue(_) => {}
            }
            self.pending = Some(self.desktop.capture(width, height));
        }
        let result = self.pending.as_mut().expect("capture started").await;
        self.pending = None;
        if let Break(update) = self.check_geometry(self.desktop.geometry()) {
            return Ok(update);
        }
        let image = match result {
            Ok(image) => image,
            Err(error) => {
                warn!(%error, "Desktop capture failed; disconnecting the client");
                return Ok(None);
            }
        };
        self.desktop
            .session
            .lock()
            .expect("desktop lock poisoned")
            .input
            .get_or_insert_default();
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(width).expect("positive main display width"),
            height: NonZeroU16::new(height).expect("positive main display height"),
            format: PixelFormat::BgrX32,
            stride: NonZeroUsize::new(usize::from(width) * 4).expect("positive row length"),
            data: image.bgra.into(),
        })))
    }
}

#[cfg(test)]
mod loopback;

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> Desktop {
        Desktop::with_geometry(
            1,
            DesktopOptions {
                native_pixels: true,
                show_cursor: true,
            },
            Geometry {
                points: DesktopSize {
                    width: 1728,
                    height: 806,
                },
                frame: DesktopSize {
                    width: 3456,
                    height: 1612,
                },
            },
        )
    }

    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1 Info Packet (INFO_RAIL and INFO_HIDEF_RAIL_SUPPORTED)
    #[test]
    fn desktop_ignores_hidef_without_rail() {
        desktop().on_client_info(ClientInfoFlags::empty()).unwrap();
        desktop().on_client_info(ClientInfoFlags::HIDEF_RAIL_SUPPORTED).unwrap();
    }

    // oracle: mutant a RemoteApp request silently receives the full desktop
    #[test]
    fn desktop_rejects_remote_app_requests() {
        assert!(desktop().on_client_info(ClientInfoFlags::RAIL).is_err());
        assert!(
            desktop()
                .on_client_info(ClientInfoFlags::RAIL | ClientInfoFlags::HIDEF_RAIL_SUPPORTED)
                .is_err()
        );
    }

    // oracle: reference Parallels 3456x1612 capture of a 1728x806 point main display
    #[test]
    fn retina_pointer_and_wheel_use_logical_points() {
        let geometry = desktop().session.lock().unwrap().geometry;
        let mut input = InputState::default();
        assert_eq!(
            input.mouse(geometry.mouse(MouseEvent::Move { x: 1800, y: 940 })),
            Some(native::InputEvent::Move { x: 900.0, y: 470.0 })
        );
        assert_eq!(
            input.mouse(geometry.mouse(MouseEvent::VerticalScroll { value: -120 })),
            Some(native::InputEvent::Scroll {
                pointer: (900, 470),
                vertical: -120,
                horizontal: 0
            })
        );
        assert!(matches!(
            geometry.mouse(MouseEvent::Button {
                x: u16::MAX,
                y: 1611,
                button: ironrdp_server::MouseButton::Left,
                pressed: false
            }),
            MouseEvent::Button {
                x: 1727,
                y: 805,
                pressed: false,
                ..
            }
        ));
    }

    // oracle: spec MS-RDPBCGR §2.2.7.1.2 Bitmap Capability Set (desktopResizeFlag)
    #[tokio::test]
    async fn resize_requires_reactivation_before_input_resumes() {
        let mut desktop = desktop();
        let mut updates = Updates::new(&desktop, Arc::default());
        assert!(matches!(
            updates.next_update().await.unwrap(),
            Some(DisplayUpdate::HidePointer)
        ));
        {
            let mut session = desktop.session.lock().unwrap();
            session.can_resize = true;
            session.input = Some(InputState::default());
        }
        let geometry = Geometry {
            points: DesktopSize {
                width: 1280,
                height: 720,
            },
            frame: DesktopSize {
                width: 2560,
                height: 1440,
            },
        };
        assert!(matches!(
            updates.check_geometry(Ok(geometry)),
            core::ops::ControlFlow::Break(Some(DisplayUpdate::Resize(size))) if size == geometry.frame
        ));
        assert!(desktop.session.lock().unwrap().input.is_none());
        drop(updates);
        assert_eq!(desktop.size().await, geometry.frame);
        let next = Updates::new(&desktop, Arc::default());
        assert!(matches!(
            next.check_geometry(Ok(geometry)),
            core::ops::ControlFlow::Continue(false)
        ));
    }

    // oracle: spec MS-RDPBCGR §2.2.7.1.2 Bitmap Capability Set (desktopResizeFlag)
    #[tokio::test]
    async fn unsupported_resize_ends_the_session() {
        let desktop = desktop();
        let updates = Updates::new(&desktop, Arc::default());
        let mut resized = updates.geometry;
        resized.frame.width = 3000;
        assert!(matches!(
            updates.check_geometry(Ok(resized)),
            core::ops::ControlFlow::Break(None)
        ));
    }
}
