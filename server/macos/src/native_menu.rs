use std::collections::HashMap;

use anyhow::{Context as _, ensure};
use ironrdp_pdu::window::IconInfo;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSColor, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSGraphicsContext, NSStringDrawing as _,
};
use objc2_application_services::AXUIElement;
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFType, CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetData, CGColorSpace, CGContext,
    CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{NSDictionary, NSString};

use super::{
    Bounds, NativeWindow, ax_attribute, ax_bounds, ax_perform, ax_string, confirm_target, is_active,
    limit_activation_wait, pointer_element, unique_window,
};
use crate::geometry::{MAX_DIMENSION, Scale};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuItem {
    pub(crate) title: String,
    pub(crate) width: u32,
    pub(crate) enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuBar {
    pub(crate) window: Option<u32>,
    pub(crate) pid: i32,
    pub(crate) zoom: Option<Bounds>,
    pub(crate) items: Vec<MenuItem>,
    pub(crate) selected: Option<(usize, Bounds)>,
}

#[derive(PartialEq)]
pub(crate) struct MenuCommand {
    window: u32,
    item: CFRetained<AXUIElement>,
    title: String,
    bounds: Bounds,
}

fn children(element: &AXUIElement) -> anyhow::Result<Vec<CFRetained<AXUIElement>>> {
    bounded_children(element, 64)
}

fn bounded_children(element: &AXUIElement, limit: usize) -> anyhow::Result<Vec<CFRetained<AXUIElement>>> {
    let children = ax_attribute(element, "AXChildren")?
        .downcast::<CFArray>()
        .ok()
        .context("invalid Accessibility element list")?;
    // SAFETY: Accessibility attribute arrays contain Core Foundation objects.
    let children = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(children) };
    ensure!(children.len() <= limit, "too many Accessibility children");
    children
        .iter()
        .map(|child| {
            child
                .downcast::<AXUIElement>()
                .ok()
                .context("invalid Accessibility child")
        })
        .collect()
}

pub(crate) fn dock_badges(pids: &[i32]) -> anyhow::Result<HashMap<i32, String>> {
    let urls: Vec<_> = pids
        .iter()
        .filter_map(|&pid| Some((pid, super::running_application(pid)?.bundleURL()?)))
        .collect();
    let dock = super::running_pid("com.apple.dock").context("Dock is unavailable")?;
    // SAFETY: Creating an application element has no preconditions.
    let app = unsafe { AXUIElement::new_application(dock) };
    limit_activation_wait(&app)?;
    let mut badges = HashMap::new();
    for list in children(&app)? {
        if ax_string(&list, "AXRole").as_deref() != Some("AXList") {
            continue;
        }
        for item in bounded_children(&list, 256)? {
            let Some(url) = super::ax_optional_attribute(&item, "AXURL")? else {
                continue;
            };
            let Some(url) = url.downcast_ref::<CFURL>() else {
                continue;
            };
            // Match the published bundle's exact URL because application names can collide.
            let mut matches = urls.iter().filter(|(_, app)| AsRef::<CFURL>::as_ref(&**app) == url);
            if let Some(&(pid, _)) = matches.next()
                && matches.next().is_none()
                && ax_string(&item, "AXSubrole").as_deref() == Some("AXApplicationDockItem")
                && let Some(label) = ax_string(&item, "AXStatusLabel")
                && !label.is_empty()
                && label.encode_utf16().count() <= 260
            {
                badges.insert(pid, label);
            }
        }
    }
    Ok(badges)
}

fn bitmap(width: usize, height: usize) -> anyhow::Result<CFRetained<CGContext>> {
    let space = CGColorSpace::new_device_rgb().context("missing RGB color space")?;
    // SAFETY: CoreGraphics owns the allocation for this bounded, packed BGRA bitmap.
    unsafe {
        CGBitmapContextCreate(
            core::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0,
        )
    }
    .context("cannot allocate menu bitmap")
}

pub(crate) fn badge_icon(label: &str) -> anyhow::Result<IconInfo> {
    let context = bitmap(32, 32)?;
    let graphics = NSGraphicsContext::graphicsContextWithCGContext_flipped(&context, false);
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&graphics));
    let rect = CGRect::new(CGPoint::ZERO, CGSize::new(32.0, 32.0));
    CGContext::clear_rect(Some(&context), rect);
    NSColor::systemRedColor().setFill();
    CGContext::fill_ellipse_in_rect(Some(&context), rect);
    let short = if label.chars().count() <= 2 {
        label
    } else if label.bytes().all(|b| b.is_ascii_digit()) {
        "99+"
    } else {
        "!"
    };
    let title = NSString::from_str(short);
    let font = NSFont::boldSystemFontOfSize(if short == "99+" { 13.0 } else { 18.0 });
    let white = NSColor::whiteColor();
    // SAFETY: These AppKit keys take an NSFont and NSColor respectively.
    let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
    let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &[&font, &white]);
    // SAFETY: The attributes have the documented types and a bitmap context is current.
    let size = unsafe { title.sizeWithAttributes(Some(&attrs)) };
    let point = CGPoint::new((32.0 - size.width) / 2.0, (32.0 - size.height) / 2.0);
    // SAFETY: Draw with the same font and color in the current context.
    unsafe { title.drawAtPoint_withAttributes(point, Some(&attrs)) };
    NSGraphicsContext::restoreGraphicsState_class();
    let image = CGBitmapContextCreateImage(Some(&context)).context("cannot draw Dock badge")?;
    super::render_icon(&image, 32).context("cannot encode Dock badge")
}

fn flag(element: &AXUIElement, name: &'static str) -> anyhow::Result<bool> {
    let value = ax_attribute(element, name)?;
    Ok(value
        .downcast_ref::<CFBoolean>()
        .context("invalid menu flag")?
        .as_bool())
}

pub(crate) fn confirm_hover(pid: i32, x: u16, y: u16, hit: &AXUIElement) -> anyhow::Result<()> {
    ensure!(
        *pointer_element(pid, x, y)? == *hit && ax_string(hit, "AXRole").as_deref() == Some("AXMenuItem"),
        "hover target changed"
    );
    Ok(())
}

pub(crate) struct StatusItem {
    pub(crate) element: CFRetained<AXUIElement>,
    pub(crate) tooltip: String,
}

impl StatusItem {
    pub(crate) fn read(pid: i32, fallback: &str) -> anyhow::Result<Vec<Self>> {
        // SAFETY: Creating an application element has no preconditions.
        let app = unsafe { AXUIElement::new_application(pid) };
        limit_activation_wait(&app)?;
        // AppKit removes the entire bar with the last item, rather than returning an empty child list.
        let Some(bar) = super::ax_optional_attribute(&app, "AXExtrasMenuBar")? else {
            return Ok(Vec::new());
        };
        let items = children(bar.downcast_ref::<AXUIElement>().context("invalid extras menu bar")?)?;
        let mut result = Vec::new();
        for element in items {
            limit_activation_wait(&element)?;
            if ax_string(&element, "AXSubrole").context("missing status item role")? != "AXMenuExtra" {
                continue;
            }
            let label = ["AXHelp", "AXDescription", "AXTitle"]
                .into_iter()
                .filter_map(|key| ax_string(&element, key))
                .find(|text| !text.is_empty());
            let mut units = 0;
            let tooltip = label
                .as_deref()
                .unwrap_or(fallback)
                .chars()
                .take_while(|ch| {
                    units += ch.len_utf16();
                    *ch != '\0' && units < 128
                })
                .collect();
            result.push(Self { element, tooltip });
        }
        Ok(result)
    }

    pub(crate) fn press(&self, pid: i32, context: bool) -> anyhow::Result<()> {
        ensure!(
            Self::read(pid, "")?.iter().any(|item| item.element == self.element) && flag(&self.element, "AXEnabled")?,
            "status item changed or disabled"
        );
        let action = if context && self.supports_context_menu()? {
            "AXShowMenu"
        } else {
            "AXPress"
        };
        // AppKit can keep the action outstanding for the entire menu tracking loop.
        super::ax_check(
            // SAFETY: The timeout is positive and scoped to this retained element.
            unsafe { self.element.set_messaging_timeout(0.04) },
            "AXUIElementSetMessagingTimeout",
        )?;
        let result = ax_perform(&self.element, action);
        if result.is_err() && self.selected() {
            return Ok(());
        }
        result
    }

    fn supports_context_menu(&self) -> anyhow::Result<bool> {
        let mut names = core::ptr::null();
        super::ax_check(
            // SAFETY: The out pointer receives a retained array of action names on success.
            unsafe { self.element.copy_action_names(core::ptr::NonNull::from(&mut names)) },
            "AXUIElementCopyActionNames",
        )?;
        let names = core::ptr::NonNull::new(names.cast_mut()).context("missing action names")?;
        // SAFETY: AXUIElementCopyActionNames returns an owned CFArray of CFString.
        let names = unsafe { CFRetained::from_raw(names.cast::<CFArray<objc2_core_foundation::CFString>>()) };
        Ok(names.iter().any(|name| name.to_string() == "AXShowMenu"))
    }

    fn selected(&self) -> bool {
        flag(&self.element, "AXSelected").unwrap_or(false)
    }

    pub(crate) fn popup(&self) -> Option<Bounds> {
        if !self.selected() {
            return None;
        }
        ax_bounds(children(&self.element).ok()?.first()?).ok()
    }

    pub(crate) fn cancel(&self) -> anyhow::Result<()> {
        let menus = children(&self.element)?;
        ax_perform(menus.first().context("missing status menu")?, "AXCancel")
    }

    pub(crate) fn command(&self, popup: &NativeWindow, point: (u16, u16)) -> anyhow::Result<MenuCommand> {
        let root = self.popup().context("missing status menu")?;
        MenuCommand::resolve(popup, point, &self.element, root, false)
    }
}

impl MenuBar {
    fn headings(pid: i32) -> anyhow::Result<(CFRetained<AXUIElement>, Vec<CFRetained<AXUIElement>>)> {
        ensure!(is_active(pid), "application is not active");
        // SAFETY: Creating an application element has no preconditions.
        let app = unsafe { AXUIElement::new_application(pid) };
        limit_activation_wait(&app)?;
        let bar = ax_attribute(&app, "AXMenuBar")?;
        let mut headings = children(bar.downcast_ref::<AXUIElement>().context("invalid menu bar")?)?;
        // The first AXMenuBar child is the Apple menu, regardless of locale.
        // Status items belong to a separate AXExtrasMenuBar.
        ensure!(1 < headings.len(), "no application menus");
        headings.remove(0);
        Ok((app, headings))
    }

    fn focused(pid: i32, windows: &[NativeWindow]) -> anyhow::Result<(Self, Vec<CFRetained<AXUIElement>>)> {
        let (app, headings) = Self::headings(pid)?;
        let focused = ax_attribute(&app, "AXFocusedWindow").ok();
        let focused = focused
            .as_ref()
            .and_then(|element| element.downcast_ref::<AXUIElement>());
        let window = focused.and_then(|element| {
            let bounds = ax_bounds(element).ok()?;
            let index = unique_window(windows, pid, bounds, || ax_string(element, "AXTitle"))?;
            (!windows[index].is_popup()).then_some(windows[index].id)
        });
        let zoom = focused
            .and_then(|element| ax_attribute(element, "AXZoomButton").ok())
            .and_then(|button| ax_bounds(button.downcast_ref::<AXUIElement>()?).ok());
        let menu = Self {
            window,
            pid,
            zoom,
            items: Vec::new(),
            selected: None,
        };
        Ok((menu, headings))
    }

    pub(crate) fn read(pid: i32, windows: &[NativeWindow]) -> anyhow::Result<Self> {
        let (mut bar, headings) = Self::focused(pid, windows)?;
        bar.items.reserve(headings.len());
        for (index, heading) in headings.iter().enumerate() {
            let title = ax_string(heading, "AXTitle").context("missing menu title")?;
            ensure!(!title.is_empty() && title.len() <= 512, "unsupported menu title");
            let width = ax_bounds(heading)?.width;
            if flag(heading, "AXSelected")? {
                let menus = children(heading)?;
                bar.selected = Some((index, ax_bounds(menus.first().context("missing dropdown")?)?));
            }
            bar.items.push(MenuItem {
                title,
                width,
                enabled: flag(heading, "AXEnabled")?,
            });
        }
        Ok(bar)
    }

    fn heading(&self, index: usize) -> anyhow::Result<CFRetained<AXUIElement>> {
        let (_, headings) = Self::headings(self.pid)?;
        let heading = headings.get(index).context("menu removed")?;
        let item = self.items.get(index).context("unknown menu")?;
        ensure!(
            ax_string(heading, "AXTitle").as_ref() == Some(&item.title) && flag(heading, "AXEnabled")?,
            "menu changed or disabled"
        );
        limit_activation_wait(heading)?;
        ensure!(is_active(self.pid), "menu application lost focus");
        Ok(heading.clone())
    }

    pub(crate) fn hover_point(&self, popup: &NativeWindow, (x, y): (u16, u16)) -> Option<(u16, u16)> {
        let Some(zoom) = self.zoom else { return Some((x, y)) };
        if self.selected.is_none()
            || popup.pid != self.pid
            || self
                .window
                .is_some_and(|window| popup.owner.is_some_and(|owner| owner != window))
            || !zoom.contains_point(x, y)
        {
            return Some((x, y));
        }
        // AppKit can start window tiling even when a dropdown covers the green button.
        // Hover on the wider side of the button, without changing the menu row.
        let left = popup.bounds.x.max(0);
        let right = popup
            .bounds
            .x
            .saturating_add_unsigned(popup.bounds.width)
            .min(i32::from(u16::MAX));
        let end = zoom.x.saturating_add_unsigned(zoom.width);
        let safe = if zoom.x.saturating_sub(left) < right.saturating_sub(end) {
            end.midpoint(right)
        } else {
            left.midpoint(zoom.x)
        };
        let safe = u16::try_from(safe).ok()?;
        (!zoom.contains_point(safe, y) && popup.bounds.contains_point(safe, y)).then_some((safe, y))
    }

    pub(crate) fn command(&self, popup: &NativeWindow, (x, y): (u16, u16)) -> anyhow::Result<MenuCommand> {
        let (index, root) = self.selected.context("no menu selected")?;
        ensure!(popup.pid == self.pid, "menu owner changed");
        let heading = self.heading(index)?;
        MenuCommand::resolve(popup, (x, y), &heading, root, true)
    }

    pub(crate) fn press(&self, index: usize, cancel: bool) -> anyhow::Result<()> {
        let heading = self.heading(index)?;
        if cancel {
            ensure!(flag(&heading, "AXSelected")?, "menu already closed");
            return ax_perform(&heading, "AXCancel");
        }
        ax_perform(&heading, "AXPress")
    }
}

impl MenuCommand {
    pub(crate) fn release(self, pressed: Self) -> anyhow::Result<()> {
        ensure!(self == pressed, "menu item changed during click");
        ax_perform(&self.item, "AXPress")
    }

    fn resolve(
        popup: &NativeWindow,
        (x, y): (u16, u16),
        heading: &AXUIElement,
        root: Bounds,
        require_active: bool,
    ) -> anyhow::Result<Self> {
        let item = confirm_target(popup, x, y, require_active, |_| false)?;
        limit_activation_wait(&item)?;
        ensure!(
            ax_string(&item, "AXRole").as_deref() == Some("AXMenuItem") && flag(&item, "AXEnabled")?,
            "not an enabled menu item"
        );
        let bounds = ax_bounds(&item)?;
        ensure!(bounds.contains_point(x, y), "menu item moved");
        let title = ax_string(&item, "AXTitle").context("missing command title")?;
        let menus = children(heading)?;
        let dropdown = menus.first().context("missing dropdown")?;
        // AppKit reuses popup windows when switching headings, even while tracking a submenu.
        let mut parent = ax_attribute(&item, "AXParent")?;
        for depth in 0..16 {
            let menu = parent.downcast_ref::<AXUIElement>().context("invalid menu parent")?;
            let rect = ax_bounds(menu)?;
            ensure!(depth != 0 || rect == popup.bounds, "popup moved");
            // A menu extra can have a proxy AXParent distinct from the element in AXExtrasMenuBar.
            if *menu == **dropdown {
                ensure!(rect == root && flag(heading, "AXSelected")?, "menu selection changed");
                return Ok(MenuCommand {
                    window: popup.id,
                    item,
                    title,
                    bounds,
                });
            }
            let owner = ax_attribute(menu, "AXParent")?;
            let owner = owner.downcast_ref::<AXUIElement>().context("invalid menu owner")?;
            ensure!(
                ax_string(owner, "AXRole").as_deref() == Some("AXMenuItem"),
                "unexpected menu owner"
            );
            parent = ax_attribute(owner, "AXParent")?;
        }
        anyhow::bail!("too many nested menus")
    }
}

pub(crate) struct Strip {
    pub(crate) menu: MenuBar,
    pub(crate) height: u32,
    pub(crate) labels: Vec<Bounds>,
    width: u32,
    scale: Scale,
}

impl Strip {
    pub(crate) fn matches(&self, menu: &MenuBar, width: u32, scale: Scale) -> bool {
        self.width == width && self.scale == scale && &self.menu == menu
    }

    pub(crate) fn new(menu: &MenuBar, width: u32, scale: Scale) -> Self {
        let row = scale.length(24);
        let mut x = 0;
        let mut height = row;
        let mut labels = Vec::new();
        for item in &menu.items {
            let w = scale.length(item.width.max(24)).min(width);
            if width - x < w {
                height += row;
                x = 0;
            }
            labels.push(Bounds {
                x: i32::try_from(x).expect("bounded window width"),
                y: i32::try_from(height - row).expect("bounded menu rows"),
                width: w,
                height: row,
            });
            x += w;
        }
        Self {
            menu: menu.clone(),
            height,
            labels,
            width,
            scale,
        }
    }

    pub(crate) fn render(&self) -> anyhow::Result<Vec<u8>> {
        ensure!(
            self.width <= u32::from(MAX_DIMENSION) && self.height <= u32::from(MAX_DIMENSION),
            "oversized menu"
        );
        let width = usize::try_from(self.width)?;
        let height = usize::try_from(self.height)?;
        let context = bitmap(width, height)?;
        let graphics = NSGraphicsContext::graphicsContextWithCGContext_flipped(&context, false);
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&graphics));
        NSColor::windowBackgroundColor().setFill();
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(
                CGPoint::ZERO,
                CGSize::new(f64::from(self.width), f64::from(self.height)),
            ),
        );
        let font_size = 13.0 * f64::from(self.scale.percent()) / 100.0;
        for (i, (item, label)) in self.menu.items.iter().zip(&self.labels).enumerate() {
            let selected = self.menu.selected.is_some_and(|(index, _)| index == i);
            let color = if selected {
                NSColor::selectedMenuItemTextColor()
            } else if item.enabled {
                NSColor::labelColor()
            } else {
                NSColor::disabledControlTextColor()
            };
            let font = if i == 0 {
                NSFont::boldSystemFontOfSize(font_size)
            } else {
                NSFont::systemFontOfSize(font_size)
            };
            // SAFETY: These immutable AppKit keys take an NSFont and NSColor respectively.
            let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
            let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &[&font, &color]);
            let title = NSString::from_str(&item.title);
            let size = CGSize::new(f64::from(label.width), f64::from(label.height));
            let origin = CGPoint::new(
                f64::from(label.x),
                f64::from(self.height) - f64::from(label.y) - size.height,
            );
            let rect = CGRect::new(origin, size);
            CGContext::save_g_state(Some(&context));
            CGContext::clip_to_rect(Some(&context), rect);
            if selected {
                NSColor::selectedContentBackgroundColor().setFill();
                CGContext::fill_rect(Some(&context), rect);
            }
            // SAFETY: The attributes use the documented key and value types for NSStringDrawing.
            let text = unsafe { title.sizeWithAttributes(Some(&attrs)) };
            let point = CGPoint::new(
                origin.x + ((size.width - text.width) / 2.0).max(0.0),
                origin.y + (size.height - text.height) / 2.0,
            );
            // SAFETY: Draw with the same validated font and color in the current bitmap context.
            unsafe { title.drawAtPoint_withAttributes(point, Some(&attrs)) };
            CGContext::restore_g_state(Some(&context));
        }
        NSColor::separatorColor().setFill();
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::ZERO, CGSize::new(f64::from(self.width), 1.0)),
        );
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(
                CGPoint::new(f64::from(self.width.saturating_sub(1)), 0.0),
                CGSize::new(1.0, f64::from(self.height)),
            ),
        );
        NSGraphicsContext::restoreGraphicsState_class();
        let data = CGBitmapContextGetData(Some(&context));
        ensure!(!data.is_null(), "missing menu bitmap");
        // SAFETY: The context owns height rows of width * 4 bytes until after the copy.
        Ok(unsafe { core::slice::from_raw_parts(data.cast::<u8>(), width * height * 4) }.to_vec())
    }
}
