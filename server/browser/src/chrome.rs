//! The browser chrome: the tab strip, the toolbar and the download bar.
//!
//! They are a small Avalonia UI tree drawn in memory by rustolonia's Rust core (`rustolonia_core::offscreen`),
//! into the frame rows the chrome owns; web content never passes through here. The model pushes what the chrome
//! shows ([`BarState`], [`Chrome::set_download_status`]) and forwards pointer input; the chrome reports what was
//! clicked as [`Command`]s and draws only what changed, reporting those rectangles as damage.
//!
//! The UI tree lives in the thread's rustolonia arena, so a `Chrome` must stay on the thread that created it.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use rustolonia_core::Value;
pub use rustolonia_core::offscreen::PixelRect;
use rustolonia_core::offscreen::{OffscreenView, PointerButton};
use rustolonia_core::props::p;
use rustolonia_core::text;
use rustolonia_core::tree::{NodeId, with_ui};
use rustolonia_core::types::Kind;
use rustolonia_core::value::Transform;

/// The tab strip and toolbar's height, in device-independent pixels.
pub const BAR_HEIGHT: f64 = 88.0;
/// The tab strip's height, in device-independent pixels.
pub const TAB_STRIP_HEIGHT: f64 = 40.0;
/// The download bar's height, in device-independent pixels.
pub const DOWNLOAD_BAR_HEIGHT: f64 = 36.0;
/// The most tabs the strip shows.
pub const TAB_SLOTS: usize = 8;
/// Steps of the loading indicator's turn.
pub const SPINNER_STEPS: u32 = 24;

const LEFT_MARGIN: f64 = 8.0;
const NEW_TAB_WIDTH: f64 = 36.0;
const MAX_TAB_WIDTH: f64 = 240.0;
const MIN_TAB_WIDTH: f64 = 40.0;
/// Below this width an inactive tab hides its close button, as the title needs the room.
const CLOSE_BUTTON_MIN_TAB_WIDTH: f64 = 76.0;

/// What a click on the chrome asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Activate(usize),
    Close(usize),
    NewTab,
    Back,
    Forward,
    Reload,
    Stop,
    CancelDownloads,
}

/// What is under a point of the chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A button: a tab, its close button, new tab, back, forward, reload or cancel.
    Button,
    /// The address field.
    Address,
    /// Chrome with nothing to click.
    Background,
}

/// A tab as the strip shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabState {
    pub title: String,
    pub loading: bool,
    pub active: bool,
}

/// What the tab strip and toolbar show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarState {
    pub tabs: Vec<TabState>,
    pub can_add_tab: bool,
    /// Back, forward and reload apply to an active tab.
    pub navigable: bool,
    /// The active tab is loading: reload becomes stop.
    pub loading: bool,
    pub address: String,
    pub focused: bool,
    /// The address selection as (anchor, caret), in characters.
    pub selection: (usize, usize),
    pub error: bool,
    pub secure: bool,
    /// The loading indicators' step, `0..SPINNER_STEPS`.
    pub spinner: u32,
}

struct TabNodes {
    button: NodeId,
    title: NodeId,
    icon: NodeId,
    spinner: NodeId,
    close: NodeId,
    separator: NodeId,
}

struct BarNodes {
    tabs: Vec<TabNodes>,
    new_tab: NodeId,
    back: NodeId,
    forward: NodeId,
    reload: NodeId,
    reload_icon: NodeId,
    stop_icon: NodeId,
    address_box: NodeId,
    address: NodeId,
    lock: NodeId,
    info: NodeId,
}

/// Where a pointer event goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Bar,
    Download,
}

pub struct Chrome {
    scale: f64,
    width: u32,
    bar: OffscreenView,
    nodes: BarNodes,
    download: OffscreenView,
    download_status: NodeId,
    commands: Rc<RefCell<Vec<Command>>>,
    /// What was last pushed to the bar, to skip unchanged updates.
    shown: Option<BarState>,
    /// The surface a pressed button went down on, which keeps the pointer until it is released.
    captured: Option<Surface>,
    /// The surface under the pointer.
    hovered: Option<Surface>,
}

impl Chrome {
    /// A chrome `width` device pixels wide at `scale`, drawing text in the system's UI font.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        install_theme();
        let bar = OffscreenView::from_xaml(&bar_xaml(), width, device_length(BAR_HEIGHT, scale), scale)
            .map_err(|error| anyhow::anyhow!("invalid chrome markup: {error}"))?;
        let download = OffscreenView::from_xaml(
            &download_xaml(),
            width,
            device_length(DOWNLOAD_BAR_HEIGHT, scale),
            scale,
        )
        .map_err(|error| anyhow::anyhow!("invalid download bar markup: {error}"))?;
        let find = |view: &OffscreenView, name: &str| {
            view.find(name)
                .ok_or_else(|| anyhow::anyhow!("chrome markup lacks {name}"))
        };
        let tabs = (0..TAB_SLOTS)
            .map(|index| {
                Ok(TabNodes {
                    button: find(&bar, &format!("Tab{index}"))?,
                    title: find(&bar, &format!("TabTitle{index}"))?,
                    icon: find(&bar, &format!("TabIcon{index}"))?,
                    spinner: find(&bar, &format!("TabSpinner{index}"))?,
                    close: find(&bar, &format!("TabClose{index}"))?,
                    separator: find(&bar, &format!("TabSeparator{index}"))?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let nodes = BarNodes {
            tabs,
            new_tab: find(&bar, "NewTab")?,
            back: find(&bar, "Back")?,
            forward: find(&bar, "Forward")?,
            reload: find(&bar, "Reload")?,
            reload_icon: find(&bar, "ReloadIcon")?,
            stop_icon: find(&bar, "StopIcon")?,
            address_box: find(&bar, "AddressBox")?,
            address: find(&bar, "Address")?,
            lock: find(&bar, "Lock")?,
            info: find(&bar, "Info")?,
        };
        let download_status = find(&download, "Status")?;
        let download_cancel = find(&download, "Cancel")?;
        let commands = Rc::new(RefCell::new(Vec::new()));
        let on = |view: &OffscreenView, node: NodeId, command: Command| {
            let commands = Rc::clone(&commands);
            view.on_click(node, move || commands.borrow_mut().push(command));
        };
        for (index, tab) in nodes.tabs.iter().enumerate() {
            on(&bar, tab.button, Command::Activate(index));
            on(&bar, tab.close, Command::Close(index));
        }
        on(&bar, nodes.new_tab, Command::NewTab);
        on(&bar, nodes.back, Command::Back);
        on(&bar, nodes.forward, Command::Forward);
        on(&download, download_cancel, Command::CancelDownloads);
        // Reload and stop share a button.
        {
            let commands = Rc::clone(&commands);
            let stop_icon = nodes.stop_icon;
            bar.on_click(nodes.reload, move || {
                let stopping = with_ui(|ui| ui.get_bool(stop_icon, p::IS_VISIBLE));
                commands
                    .borrow_mut()
                    .push(if stopping { Command::Stop } else { Command::Reload });
            });
        }
        let mut chrome = Self {
            scale,
            width,
            bar,
            nodes,
            download,
            download_status,
            commands,
            shown: None,
            captured: None,
            hovered: None,
        };
        chrome.bar.update();
        chrome.download.update();
        Ok(chrome)
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Draws text in `family`, a font family the font database holds (see [`load_font`]).
    pub fn set_font_family(&mut self, family: &str) {
        let windows = [self.bar.window(), self.download.window()];
        with_ui(|ui| {
            for window in windows {
                set(ui, window, p::FONT_FAMILY, Value::from(family));
            }
        });
        self.bar.update();
        self.download.update();
    }

    /// The tab strip and toolbar's height in device pixels.
    pub fn bar_height(&self) -> u32 {
        self.bar.pixel_size().1
    }

    /// The download bar's height in device pixels.
    pub fn download_height(&self) -> u32 {
        self.download.pixel_size().1
    }

    /// Changes the width or scale; the next render draws everything.
    pub fn resize(&mut self, width: u32, scale: f64) {
        if width == self.width && scale == self.scale {
            return;
        }
        self.width = width;
        self.scale = scale;
        self.bar.resize(width, device_length(BAR_HEIGHT, scale), scale);
        self.download
            .resize(width, device_length(DOWNLOAD_BAR_HEIGHT, scale), scale);
        // Tab widths follow the width.
        self.shown = None;
    }

    /// Shows `state` in the tab strip and toolbar.
    pub fn show(&mut self, state: &BarState) {
        if self.shown.as_ref() == Some(state) {
            return;
        }
        let logical_width = f64::from(self.width) / self.scale;
        let count = state.tabs.len().min(TAB_SLOTS);
        let room = logical_width - LEFT_MARGIN - NEW_TAB_WIDTH - 8.0;
        let tab_width = (room / count.max(1) as f64).clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH).floor();
        let previous = self.shown.take();
        let address = self.nodes.address;
        let focused_before = previous.as_ref().is_some_and(|shown| shown.focused);
        with_ui(|ui| {
            for (index, nodes) in self.nodes.tabs.iter().enumerate() {
                let tab = state.tabs.get(index);
                set(ui, nodes.button, p::IS_VISIBLE, Value::Bool(tab.is_some()));
                let Some(tab) = tab else { continue };
                set(ui, nodes.button, p::WIDTH, Value::Double(tab_width));
                set_class(ui, nodes.button, "active", tab.active);
                let title = if tab.title.is_empty() {
                    "New Tab"
                } else {
                    tab.title.as_str()
                };
                set(ui, nodes.title, p::TEXT, Value::from(title));
                set(ui, nodes.icon, p::IS_VISIBLE, Value::Bool(!tab.loading));
                set(ui, nodes.spinner, p::IS_VISIBLE, Value::Bool(tab.loading));
                if tab.loading {
                    let angle = f64::from(state.spinner % SPINNER_STEPS) * 360.0 / f64::from(SPINNER_STEPS);
                    set(
                        ui,
                        nodes.spinner,
                        p::RENDER_TRANSFORM,
                        Value::Transform(Rc::new(Transform::Rotate { angle })),
                    );
                }
                let close = tab.active || CLOSE_BUTTON_MIN_TAB_WIDTH <= tab_width;
                set(ui, nodes.close, p::IS_VISIBLE, Value::Bool(close));
                // Separators part inactive neighbours, as the active tab stands out on its own.
                let next_active = state.tabs.get(index + 1).is_some_and(|next| next.active);
                let separator = !tab.active && !next_active && index + 1 < count;
                set(ui, nodes.separator, p::IS_VISIBLE, Value::Bool(separator));
            }
            set(ui, self.nodes.new_tab, p::IS_VISIBLE, Value::Bool(state.can_add_tab));
            for button in [self.nodes.back, self.nodes.forward, self.nodes.reload] {
                set(ui, button, p::IS_ENABLED, Value::Bool(state.navigable));
            }
            set(ui, self.nodes.reload_icon, p::IS_VISIBLE, Value::Bool(!state.loading));
            set(ui, self.nodes.stop_icon, p::IS_VISIBLE, Value::Bool(state.loading));
            set(
                ui,
                self.nodes.lock,
                p::IS_VISIBLE,
                Value::Bool(state.secure && !state.focused),
            );
            set(
                ui,
                self.nodes.info,
                p::IS_VISIBLE,
                Value::Bool(!state.secure && !state.focused),
            );
            set_class(ui, self.nodes.address_box, "error", state.error);
            set(ui, address, p::TEXT, Value::from(state.address.as_str()));
        });
        if state.focused != focused_before || previous.is_none() {
            self.bar.focus(state.focused.then_some(address), false);
        }
        // Focus can move the caret, so the selection goes in after it.
        let (anchor, caret) = state.selection;
        with_ui(|ui| {
            // A caret index clears the selection, which the selection end then extends from the anchor.
            ui.set(address, p::CARET_INDEX, Value::Int(char_count(anchor)));
            ui.set(address, p::SELECTION_END, Value::Int(char_count(caret)));
        });
        self.shown = Some(state.clone());
        // Hit testing reads the layout, so it must reflect what was just shown.
        self.bar.update();
    }

    /// Shows `status` in the download bar.
    pub fn set_download_status(&mut self, status: &str) {
        let node = self.download_status;
        with_ui(|ui| set(ui, node, p::TEXT, Value::from(status)));
        self.download.update();
    }

    /// The address selection as (anchor, caret) in characters, as pointer input left it.
    pub fn address_selection(&self) -> (usize, usize) {
        let address = self.nodes.address;
        with_ui(|ui| {
            let index = |prop| usize::try_from(ui.get_i64(address, prop)).unwrap_or(0);
            (index(p::SELECTION_START), index(p::SELECTION_END))
        })
    }

    /// Renders the tab strip and toolbar into `target`, BGRA rows of `stride` bytes, and returns what changed.
    pub fn render_bar(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.bar.render(target, stride)
    }

    /// Renders the download bar into `target`, BGRA rows of `stride` bytes from the bar's top, and returns what
    /// changed.
    pub fn render_download(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.download.render(target, stride)
    }

    /// Draws the whole tab strip and toolbar into `target`, leaving what [`Self::render_bar`] tracks alone.
    pub fn snapshot_bar(&mut self, target: &mut [u8], stride: usize) {
        self.bar.snapshot(target, stride);
    }

    /// Draws the whole download bar into `target`, leaving what [`Self::render_download`] tracks alone.
    pub fn snapshot_download(&mut self, target: &mut [u8], stride: usize) {
        self.download.snapshot(target, stride);
    }

    /// Makes the next renders draw everything, for a frame that was recomposed.
    pub fn invalidate(&mut self) {
        self.bar.invalidate();
        self.download.invalidate();
    }

    /// What is at (`x`, `y`) of the tab strip and toolbar, in device pixels.
    pub fn hit_bar(&self, x: f64, y: f64) -> Hit {
        self.classify(&self.bar, x, y)
    }

    /// What is at (`x`, `y`) of the download bar, in device pixels from its top.
    pub fn hit_download(&self, x: f64, y: f64) -> Hit {
        self.classify(&self.download, x, y)
    }

    fn classify(&self, view: &OffscreenView, x: f64, y: f64) -> Hit {
        let Some(hit) = view.hit_test(x, y) else {
            return Hit::Background;
        };
        let address_box = self.nodes.address_box;
        with_ui(|ui| {
            let mut node = Some(hit);
            while let Some(current) = node {
                if current == address_box {
                    return Hit::Address;
                }
                if ui.kind(current) == Kind::Button {
                    return if ui.get_bool(current, p::IS_ENABLED) {
                        Hit::Button
                    } else {
                        Hit::Background
                    };
                }
                node = ui.parent(current).or_else(|| ui.node(current).inheritance_parent);
            }
            Hit::Background
        })
    }

    /// Moves the pointer to (`x`, `y`) device pixels of the surface given by `download_top`: the download bar when
    /// it shows and `y` is below its top, else the bar. A surface that holds a pressed button keeps the pointer.
    pub fn pointer_move(&mut self, x: f64, y: f64, download_top: Option<u32>) {
        let surface = self.captured.or_else(|| self.surface_at(y, download_top));
        if self.hovered != surface {
            match self.hovered {
                Some(Surface::Bar) => self.bar.pointer_leave(),
                Some(Surface::Download) => self.download.pointer_leave(),
                None => {}
            }
            self.hovered = surface;
        }
        match surface {
            Some(Surface::Bar) => self.bar.pointer_move(x, y),
            Some(Surface::Download) => self.download.pointer_move(x, y - top(download_top)),
            None => {}
        }
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels, as for [`Self::pointer_move`], and returns
    /// what that clicked.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool, download_top: Option<u32>) -> Vec<Command> {
        self.pointer_move(x, y, download_top);
        let surface = self.captured.or_else(|| self.surface_at(y, download_top));
        match surface {
            Some(Surface::Bar) => self.bar.pointer_button(x, y, PointerButton::Left, pressed),
            Some(Surface::Download) => {
                self.download
                    .pointer_button(x, y - top(download_top), PointerButton::Left, pressed);
            }
            None => {}
        }
        self.captured = if pressed { surface } else { None };
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// The pointer left the chrome.
    pub fn pointer_leave(&mut self) {
        if self.captured.is_some() {
            return;
        }
        match self.hovered.take() {
            Some(Surface::Bar) => self.bar.pointer_leave(),
            Some(Surface::Download) => self.download.pointer_leave(),
            None => {}
        }
    }

    /// Whether a button pressed on the chrome is still down.
    pub fn has_capture(&self) -> bool {
        self.captured.is_some()
    }

    /// How long until the chrome changes on its own (a timer or an animation), so the next render picks it up; `None`
    /// when nothing is scheduled.
    pub fn next_wakeup(&self) -> Option<std::time::Duration> {
        rustolonia_core::offscreen::next_wakeup()
    }

    fn surface_at(&self, y: f64, download_top: Option<u32>) -> Option<Surface> {
        if let Some(top) = download_top
            && f64::from(top) <= y
        {
            return Some(Surface::Download);
        }
        (0.0 <= y && y < f64::from(self.bar_height())).then_some(Surface::Bar)
    }
}

/// Loads the font `bytes` hold into the font database and returns its family name.
pub fn load_font(bytes: Vec<u8>) -> anyhow::Result<String> {
    let known: HashSet<_> = text::with_fonts(|fonts| fonts.db().faces().map(|face| face.id).collect());
    text::load_font_data(bytes);
    text::with_fonts(|fonts| {
        fonts
            .db()
            .faces()
            .filter(|face| !known.contains(&face.id))
            .find_map(|face| face.families.first().map(|(name, _)| name.clone()))
    })
    .ok_or_else(|| anyhow::anyhow!("invalid shell font"))
}

/// Installs the Fluent theme into this thread's UI tree, once.
fn install_theme() {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if !INSTALLED.with(|installed| installed.replace(true)) {
        with_ui(rustolonia_theme_fluent::install);
    }
}

/// A character index as the text box stores it.
fn char_count(index: usize) -> i64 {
    i64::try_from(index).unwrap_or(i64::MAX)
}

fn top(download_top: Option<u32>) -> f64 {
    download_top.map_or(0.0, f64::from)
}

/// `length` device-independent pixels in device pixels at `scale`.
pub fn device_length(length: f64, scale: f64) -> u32 {
    // Clamped to a few thousand pixels, so the cast is exact.
    (length * scale).round().clamp(1.0, 4096.0) as u32
}

fn set(ui: &mut rustolonia_core::Ui, node: NodeId, prop: rustolonia_core::props::Prop, value: Value) {
    if !ui.get(node, prop).same(&value) {
        ui.set(node, prop, value);
    }
}

fn set_class(ui: &mut rustolonia_core::Ui, node: NodeId, class: &str, on: bool) {
    if ui.node(node).has_class(class) != on {
        if on {
            ui.add_class(node, class);
        } else {
            ui.remove_class(node, class);
        }
    }
}

// Icons are strokes in a 16-unit box.
const BACK: &str = "M13,8 H3 M7.5,3.5 L3,8 L7.5,12.5";
const FORWARD: &str = "M3,8 H13 M8.5,3.5 L13,8 L8.5,12.5";
const RELOAD: &str = "M13.2,8.6 A5.3,5.3 0 1 1 11.6,4.1 M12.4,1.6 V4.8 H9.2";
const STOP: &str = "M4,4 L12,12 M12,4 L4,12";
const PLUS: &str = "M8,3 V13 M3,8 H13";
const CLOSE: &str = "M4,4 L10,10 M10,4 L4,10";
const GLOBE: &str = "M8,1.75 A6.25,6.25 0 1 0 8,14.25 A6.25,6.25 0 1 0 8,1.75 M1.75,8 H14.25 M8,1.75 C5.9,4 5.9,12 8,14.25 \
                     M8,1.75 C10.1,4 10.1,12 8,14.25";
const SPINNER: &str = "M8,2 A6,6 0 1 1 2,8";
const LOCK: &str = "M5,7 V5.2 A3,3 0 0 1 11,5.2 V7 M4,7 H12 V13.5 H4 Z";
const INFO: &str = "M8,1.75 A6.25,6.25 0 1 0 8,14.25 A6.25,6.25 0 1 0 8,1.75 M8,7.2 V11.3 M8,4.8 V4.9";
const DOWNLOAD: &str = "M8,2 V10 M4.5,6.8 L8,10.3 L11.5,6.8 M3,13.5 H13";

const STYLES: &str = r##"
  <Window.Styles>
    <Style Selector="Button.chrome">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="Foreground" Value="#3C4043"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="Focusable" Value="False"/>
      <Setter Property="RenderTransform" Value="none"/>
      <Setter Property="HorizontalContentAlignment" Value="Center"/>
      <Setter Property="VerticalContentAlignment" Value="Center"/>
      <Setter Property="Template">
        <ControlTemplate>
          <Border Name="Bg" Background="{TemplateBinding Background}" CornerRadius="{TemplateBinding CornerRadius}">
            <ContentPresenter Name="Presenter" Content="{TemplateBinding Content}"
                              Padding="{TemplateBinding Padding}"
                              HorizontalContentAlignment="{TemplateBinding HorizontalContentAlignment}"
                              VerticalContentAlignment="{TemplateBinding VerticalContentAlignment}"/>
          </Border>
        </ControlTemplate>
      </Setter>
    </Style>
    <Style Selector="Button.chrome:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#14202124"/>
    </Style>
    <Style Selector="Button.chrome:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#29202124"/>
    </Style>
    <Style Selector="Button.chrome:disabled">
      <Setter Property="Opacity" Value="0.38"/>
    </Style>
    <Style Selector="Button.round">
      <Setter Property="Width" Value="34"/>
      <Setter Property="Height" Value="34"/>
      <Setter Property="CornerRadius" Value="17"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.small">
      <Setter Property="Width" Value="20"/>
      <Setter Property="Height" Value="20"/>
      <Setter Property="CornerRadius" Value="10"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.tab">
      <Setter Property="ClickMode" Value="Press"/>
      <Setter Property="Height" Value="34"/>
      <Setter Property="CornerRadius" Value="9,9,0,0"/>
      <Setter Property="VerticalAlignment" Value="Bottom"/>
      <Setter Property="HorizontalContentAlignment" Value="Stretch"/>
      <Setter Property="Foreground" Value="#45474A"/>
    </Style>
    <Style Selector="Button.tab:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#EBEDF0"/>
    </Style>
    <Style Selector="Button.tab:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#E3E5E8"/>
    </Style>
    <Style Selector="Button.tab.active">
      <Setter Property="Foreground" Value="#1F1F1F"/>
    </Style>
    <Style Selector="Button.tab.active /template/ Border#Bg">
      <Setter Property="Background" Value="#FFFFFF"/>
    </Style>
    <Style Selector="Path.icon">
      <Setter Property="Width" Value="16"/>
      <Setter Property="Height" Value="16"/>
      <Setter Property="Stretch" Value="None"/>
      <Setter Property="Stroke" Value="#3C4043"/>
      <Setter Property="StrokeThickness" Value="1.6"/>
      <Setter Property="StrokeLineCap" Value="Round"/>
      <Setter Property="StrokeJoin" Value="Round"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="HorizontalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Path.tiny">
      <Setter Property="Width" Value="14"/>
      <Setter Property="Height" Value="14"/>
      <Setter Property="StrokeThickness" Value="1.5"/>
    </Style>
    <Style Selector="Path.faint">
      <Setter Property="Stroke" Value="#5F6368"/>
    </Style>
    <Style Selector="Path.spinner">
      <Setter Property="Stroke" Value="#1A73E8"/>
      <Setter Property="StrokeThickness" Value="2"/>
      <Setter Property="RenderTransformOrigin" Value="50%,50%"/>
    </Style>
    <Style Selector="Border.address">
      <Setter Property="Background" Value="#F1F3F4"/>
      <Setter Property="BorderBrush" Value="Transparent"/>
    </Style>
    <Style Selector="Border.address:pointerover">
      <Setter Property="Background" Value="#E8EAED"/>
    </Style>
    <Style Selector="Border.address:focus-within">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#1A73E8"/>
    </Style>
    <Style Selector="Border.address.error:not(:focus-within)">
      <Setter Property="BorderBrush" Value="#D93025"/>
    </Style>
    <Style Selector="TextBox.address">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="MinHeight" Value="0"/>
      <Setter Property="MinWidth" Value="0"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="FontSize" Value="14"/>
      <Setter Property="Foreground" Value="#202124"/>
      <Setter Property="CaretBrush" Value="#202124"/>
      <Setter Property="SelectionBrush" Value="#A8C7FA"/>
      <Setter Property="SelectionForegroundBrush" Value="#202124"/>
      <Setter Property="CaretBlinkInterval" Value="0"/>
      <Setter Property="VerticalContentAlignment" Value="Center"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="ContextFlyout" Value="{x:Null}"/>
    </Style>
    <Style Selector="TextBox.address /template/ Border#PART_BorderElement, TextBox.address:pointerover /template/ Border#PART_BorderElement, TextBox.address:focus /template/ Border#PART_BorderElement">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
    </Style>
    <Style Selector="TextBox.address:pointerover, TextBox.address:focus">
      <Setter Property="Foreground" Value="#202124"/>
    </Style>
    <Style Selector="Border.address.error TextBox.address">
      <Setter Property="Foreground" Value="#B3261E"/>
    </Style>
  </Window.Styles>"##;

fn tab_xaml(index: usize) -> String {
    format!(
        r##"
      <Button Name="Tab{index}" Classes="chrome tab" IsVisible="False">
        <Grid ColumnDefinitions="Auto,*,Auto" Margin="12,0,6,0">
          <Grid Width="16" Height="16" VerticalAlignment="Center">
            <Path Name="TabIcon{index}" Classes="icon tiny faint" Data="{GLOBE}"/>
            <Path Name="TabSpinner{index}" Classes="icon spinner" Data="{SPINNER}" IsVisible="False"/>
          </Grid>
          <TextBlock Name="TabTitle{index}" Grid.Column="1" Margin="8,0,4,0" VerticalAlignment="Center"
                     FontSize="12.5" TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          <Button Name="TabClose{index}" Grid.Column="2" Classes="chrome small">
            <Path Classes="icon tiny" Data="{CLOSE}"/>
          </Button>
          <Border Name="TabSeparator{index}" Grid.Column="2" Width="1" Height="18" Margin="0,0,-6,0"
                  HorizontalAlignment="Right" VerticalAlignment="Center" Background="#B5BAC1" IsVisible="False"/>
        </Grid>
      </Button>"##
    )
}

fn bar_xaml() -> String {
    let tabs: String = (0..TAB_SLOTS).map(tab_xaml).collect();
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#DFE3E8" FontFamily="$Default">
  {STYLES}
  <Grid RowDefinitions="{TAB_STRIP_HEIGHT},*">
    <StackPanel Orientation="Horizontal" Margin="{LEFT_MARGIN},0,0,0">
      {tabs}
      <Button Name="NewTab" Classes="chrome" Width="28" Height="28" CornerRadius="14" Margin="6,0,0,3"
              VerticalAlignment="Center">
        <Path Classes="icon" Data="{PLUS}"/>
      </Button>
    </StackPanel>
    <Border Grid.Row="1" Background="#FFFFFF" BorderBrush="#DADCE0" BorderThickness="0,0,0,1">
      <DockPanel Margin="6,0,10,0">
        <Button Name="Back" Classes="chrome round" DockPanel.Dock="Left">
          <Path Classes="icon" Data="{BACK}"/>
        </Button>
        <Button Name="Forward" Classes="chrome round" DockPanel.Dock="Left" Margin="2,0,0,0">
          <Path Classes="icon" Data="{FORWARD}"/>
        </Button>
        <Button Name="Reload" Classes="chrome round" DockPanel.Dock="Left" Margin="2,0,0,0">
          <Grid>
            <Path Name="ReloadIcon" Classes="icon" Data="{RELOAD}"/>
            <Path Name="StopIcon" Classes="icon" Data="{STOP}" IsVisible="False"/>
          </Grid>
        </Button>
        <Border Name="AddressBox" Classes="address" Height="36" CornerRadius="18" BorderThickness="2"
                Margin="8,0,0,0" VerticalAlignment="Center" Cursor="Ibeam">
          <DockPanel Margin="12,0,14,0">
            <Grid DockPanel.Dock="Left" Width="16" Margin="0,0,10,0" VerticalAlignment="Center">
              <Path Name="Lock" Classes="icon tiny faint" Data="{LOCK}"/>
              <Path Name="Info" Classes="icon tiny faint" Data="{INFO}" IsVisible="False"/>
            </Grid>
            <TextBox Name="Address" Classes="address"/>
          </DockPanel>
        </Border>
      </DockPanel>
    </Border>
  </Grid>
</Window>"##
    )
}

fn download_xaml() -> String {
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#F8F9FA" FontFamily="$Default">
  {STYLES}
  <Border BorderBrush="#DADCE0" BorderThickness="0,1,0,0">
    <DockPanel Margin="12,0,8,0">
      <Button Name="Cancel" Classes="chrome" DockPanel.Dock="Right" Height="28" CornerRadius="14" Padding="14,0"
              VerticalAlignment="Center" Background="#E8EAED" Foreground="#1F1F1F" FontSize="12.5"
              Content="Cancel all"/>
      <Path DockPanel.Dock="Left" Classes="icon faint" Data="{DOWNLOAD}" Margin="0,0,10,0"/>
      <TextBlock Name="Status" VerticalAlignment="Center" FontSize="12.5" Foreground="#3C4043"
                 TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
    </DockPanel>
  </Border>
</Window>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lengths_round_and_stay_positive() {
        assert_eq!(device_length(88.0, 1.0), 88);
        assert_eq!(device_length(88.0, 1.5), 132);
        assert_eq!(device_length(88.0, 1.25), 110);
        assert_eq!(device_length(36.0, 0.0), 1);
    }
}
