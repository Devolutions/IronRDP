use core::time::Duration;
use std::collections::{BTreeMap, HashMap};

use ironrdp_pdu::window::{
    IconInfo, IconSource, MonitoredDesktop, NotifyIconOrder, NotifyIconState, ShowState, WindowOrder, WindowOrderBody,
    WindowPoint, WindowSize, WindowState, WindowStyle, WindowingOrder,
};
use ironrdp_rail::{NotifyEventMessage, NotifyEventPdu, SystemParameterRectangle};
use tokio::time::Instant;
use tracing::{debug, trace, warn};

use super::PublishedApp;
use crate::native::menu::StatusItem;
use crate::native::{self, Bounds};

struct Icon {
    pid: i32,
    item: StatusItem,
}

#[derive(Default)]
pub(super) struct Tray {
    // Each status item gets a hidden owner independent of the lifetime of any document.
    icons: BTreeMap<u32, Icon>,
    next_scan: Option<Instant>,
    selected: Option<(u32, Bounds)>,
    pub(super) taskbar: Option<SystemParameterRectangle>,
    pub(super) badges: HashMap<i32, String>,
}

impl Tray {
    pub(super) fn is_empty(&self) -> bool {
        self.icons.is_empty()
    }

    pub(super) fn menu(&self) -> Option<(i32, &StatusItem, Bounds)> {
        let (id, root) = self.selected?;
        let icon = self.icons.get(&id)?;
        Some((icon.pid, &icon.item, root))
    }

    pub(super) fn place_menu(&self, area: Bounds, root: Bounds, mut menu: Bounds) -> Bounds {
        // Notify Event carries no pointer coordinates, so anchor the popup at the notification end of the bar.
        let right = area.x.saturating_add_unsigned(area.width);
        let bottom = area.y.saturating_add_unsigned(area.height);
        let mut x = right.saturating_sub_unsigned(root.width);
        let mut y = bottom.saturating_sub_unsigned(root.height);
        if let Some(bar) = self.taskbar {
            if bar.bottom - bar.top < bar.right - bar.left {
                y = if bar.top == 0 {
                    i32::from(bar.bottom)
                } else {
                    i32::from(bar.top).saturating_sub_unsigned(root.height)
                };
            } else {
                x = if bar.left == 0 {
                    i32::from(bar.right)
                } else {
                    i32::from(bar.left).saturating_sub_unsigned(root.width)
                };
            }
        }
        menu.x = x.saturating_add(menu.x.saturating_sub(root.x));
        menu.y = y.saturating_add(menu.y.saturating_sub(root.y));
        if x < menu.x && right < menu.x.saturating_add_unsigned(menu.width) {
            menu.x = x.saturating_sub_unsigned(menu.width);
        } else if menu.x < x && menu.x < area.x {
            menu.x = x.saturating_add_unsigned(root.width);
        }
        let placed = menu.fit_inside(area);
        Bounds {
            x: placed.x,
            y: placed.y,
            ..menu
        }
    }

    pub(super) fn refresh(
        &mut self,
        apps: &HashMap<i32, PublishedApp>,
        next_id: &mut u32,
        allowed: bool,
        has_menu: bool,
        overlays: bool,
    ) -> Vec<WindowingOrder> {
        let mut orders = Vec::new();
        self.badges
            .retain(|pid, _| allowed && overlays && apps.contains_key(pid));
        self.icons.retain(|&id, icon| {
            if allowed && apps.contains_key(&icon.pid) {
                return true;
            }
            remove(&mut orders, id);
            false
        });
        let now = Instant::now();
        if allowed && !apps.is_empty() && self.next_scan.is_none_or(|deadline| deadline <= now) {
            self.next_scan = Some(now + Duration::from_secs(1));
            if overlays {
                match native::menu::dock_badges(&apps.keys().copied().collect::<Vec<_>>()) {
                    Ok(badges) => self.badges = badges,
                    Err(error) => trace!(%error, "Dock badges unavailable"),
                }
            }
            for (&pid, app) in apps {
                let Some([_, image, _]) = &app.icons else { continue };
                match StatusItem::read(pid, &app.bundle_id) {
                    Ok(items) => self.sync(&mut orders, next_id, pid, image, items),
                    Err(error) => trace!(pid, %error, "Status items unavailable"),
                }
            }
        }
        self.selected = if has_menu {
            self.icons.iter().find_map(|(&id, icon)| Some((id, icon.item.popup()?)))
        } else {
            None
        };
        orders
    }

    fn sync(
        &mut self,
        orders: &mut Vec<WindowingOrder>,
        next_id: &mut u32,
        pid: i32,
        image: &IconInfo,
        mut items: Vec<StatusItem>,
    ) {
        self.icons.retain(|&id, icon| {
            if icon.pid != pid {
                return true;
            }
            let Some(index) = items.iter().position(|item| item.element == icon.item.element) else {
                remove(orders, id);
                return false;
            };
            let item = items.swap_remove(index);
            if item.tooltip != icon.item.tooltip {
                orders.push(notification(id, &item, None));
            }
            icon.item = item;
            true
        });
        for item in items {
            if *next_id == MonitoredDesktop::NO_ACTIVE_WINDOW {
                warn!("RAIL window ID space exhausted");
                break;
            }
            let window_id = *next_id;
            *next_id += 1;
            orders.push(WindowingOrder::Window(WindowOrder {
                window_id,
                is_new: true,
                body: WindowOrderBody::State(Box::new(WindowState {
                    owner_window_id: Some(0),
                    style: Some(WindowStyle {
                        style: 0x8000_0000,
                        extended_style: 0x80,
                    }),
                    show_state: Some(ShowState::Hide),
                    window_offset: Some(WindowPoint { x: 0, y: 0 }),
                    window_size: Some(WindowSize { width: 1, height: 1 }),
                    ..WindowState::default()
                })),
            }));
            debug!(pid, window_id, "Publishing status item");
            orders.push(notification(window_id, &item, Some(image)));
            self.icons.insert(window_id, Icon { pid, item });
        }
    }

    pub(super) fn owner(&self, id: u32) -> Option<i32> {
        self.icons.get(&id).map(|icon| icon.pid)
    }

    pub(super) fn notify(&mut self, apps: &HashMap<i32, PublishedApp>, event: NotifyEventPdu) -> bool {
        let Some(icon) = self
            .icons
            .get(&event.window_id)
            .filter(|_| event.notify_icon_id == event.window_id)
        else {
            return false;
        };
        debug!(?event, "Received notification icon event");
        // Version 3 mstsc sends button-up followed by the semantic action for the same click.
        let context = match event.message {
            NotifyEventMessage::Select | NotifyEventMessage::KeySelect => false,
            NotifyEventMessage::ContextMenu => true,
            _ => return false,
        };
        if let Some(app) = apps.get(&icon.pid)
            && native::is_running(icon.pid, &app.bundle_id) == Some(true)
            && native::Permissions::query().accessibility
        {
            self.next_scan = None;
            let result = if self.selected.is_some_and(|(id, _)| id == event.window_id) {
                icon.item.cancel()
            } else {
                icon.item.press(icon.pid, context)
            };
            if let Err(error) = result {
                debug!(%error, "Cannot activate status item");
                return false;
            }
            return true;
        }
        false
    }
}

fn notification(window_id: u32, item: &StatusItem, image: Option<&IconInfo>) -> WindowingOrder {
    WindowingOrder::NotifyIcon(NotifyIconOrder {
        window_id,
        notify_icon_id: window_id,
        is_new: image.is_some(),
        state: Some(Box::new(NotifyIconState {
            version: image.map(|_| 3),
            tooltip: Some(item.tooltip.clone()),
            icon: image.cloned().map(IconSource::Icon),
            ..NotifyIconState::default()
        })),
    })
}

fn remove(orders: &mut Vec<WindowingOrder>, window_id: u32) {
    orders.push(WindowingOrder::NotifyIcon(NotifyIconOrder {
        window_id,
        notify_icon_id: window_id,
        is_new: false,
        state: None,
    }));
    orders.push(WindowingOrder::Window(WindowOrder {
        window_id,
        is_new: false,
        body: WindowOrderBody::Deleted,
    }));
}

#[cfg(test)]
mod tests {
    use objc2_application_services::AXUIElement;

    use super::*;

    // oracle: spec MS-RDPERP §2.2.2.4.1 RAIL_SPI_TASKBARPOS describes the taskbar rectangle.
    // oracle: mutant a top taskbar still opens its menu at the bottom of the desktop.
    #[tokio::test]
    async fn tray_popup_opens_below_a_top_taskbar() {
        use ironrdp_rail::{ClientSystemParameter, ClientSystemParametersPdu, RailPdu, SystemParameterRectangle};

        use super::super::tests::{controller, window};
        use crate::geometry::{Layout, Scale};

        let mut controller = controller();
        controller.layout = Layout::single(1440, 900, Scale::ONE);
        controller
            .on_rail(RailPdu::ClientSystemParameters(ClientSystemParametersPdu {
                parameter: ClientSystemParameter::TaskbarPosition(SystemParameterRectangle {
                    left: 0,
                    top: 0,
                    right: 1440,
                    bottom: 40,
                }),
            }))
            .await;
        let mut menu = window(42, 101);
        menu.bounds.width = 200;
        menu.bounds.height = 130;
        controller.tray.icons.insert(
            1,
            Icon {
                pid: menu.pid,
                item: StatusItem {
                    // SAFETY: The test uses the element only for identity.
                    element: unsafe { AXUIElement::new_system_wide() },
                    tooltip: String::new(),
                },
            },
        );
        controller.tray.selected = Some((1, menu.bounds));
        // oracle: reference AppKit leaves the status menu on screen while its application is hidden.
        let mut current = vec![menu];
        controller.sync_hidden_apps(&mut current, &[1]);
        let orders = controller.window_orders(&current);
        assert!(orders.iter().any(|order| matches!(
            order,
            WindowingOrder::Window(WindowOrder { body: WindowOrderBody::State(s), .. })
                if s.window_offset == Some(WindowPoint { x: 1240, y: 40 })
        )));
    }

    // oracle: spec MS-RDPERP §3.3.5.1.7 Constructing Notification Icon Orders and §3.2.5.1.7
    #[test]
    fn tooltip_updates_and_deletion_address_the_original_icon() {
        let mut tray = Tray::default();
        let mut id = 1;
        let mut orders = Vec::new();
        let image = IconInfo {
            cache_entry: IconInfo::NO_CACHE_ENTRY,
            cache_id: IconInfo::NO_CACHE_ID,
            bpp: 32,
            width: 1,
            height: 1,
            bits_mask: vec![0; 4],
            bits_color: vec![255; 4],
            color_table: Vec::new(),
        };
        // SAFETY: The test uses the element only for identity and sends no Accessibility requests.
        let element = unsafe { AXUIElement::new_system_wide() };
        let item = |label: &str| StatusItem {
            element: element.clone(),
            tooltip: label.into(),
        };
        tray.sync(&mut orders, &mut id, 10, &image, vec![item("idle")]);
        let [WindowingOrder::Window(owner), WindowingOrder::NotifyIcon(created)] = orders.as_slice() else {
            panic!("missing owner or icon");
        };
        assert!(created.is_new && created.state.as_ref().unwrap().icon.is_some());
        assert_eq!(owner.window_id, created.window_id);
        let key = (created.window_id, created.notify_icon_id);
        orders.clear();
        let second = || StatusItem {
            // SAFETY: A distinct element stands in for another status item without sending any AX requests.
            element: unsafe { AXUIElement::new_application(10) },
            tooltip: "second".into(),
        };
        tray.sync(&mut orders, &mut id, 10, &image, vec![second(), item("busy")]);
        let [
            WindowingOrder::NotifyIcon(update),
            WindowingOrder::Window(_),
            WindowingOrder::NotifyIcon(other),
        ] = orders.as_slice()
        else {
            panic!("missing tooltip update or second icon")
        };
        // oracle: spec MS-RDPERP §2.2.1.3.2.1 NotifyIconId should be unique within an application.
        assert_ne!(other.notify_icon_id, key.1);
        assert!(!update.is_new);
        assert_eq!((update.window_id, update.notify_icon_id), key);
        assert_eq!(update.state.as_ref().unwrap().tooltip.as_deref(), Some("busy"));
        orders.clear();
        tray.sync(&mut orders, &mut id, 10, &image, vec![second()]);
        let [WindowingOrder::NotifyIcon(deleted), WindowingOrder::Window(owner)] = orders.as_slice() else {
            panic!("missing icon or owner deletion");
        };
        assert_eq!((deleted.window_id, deleted.notify_icon_id), key);
        assert!(deleted.state.is_none());
        assert_eq!(owner.window_id, key.0);
        assert!(matches!(owner.body, WindowOrderBody::Deleted));
        assert!(tray.owner(key.0).is_none());
    }
}
